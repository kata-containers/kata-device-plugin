// Copyright (c) NVIDIA CORPORATION
// SPDX-License-Identifier: Apache-2.0

//! The wire schema of the fabric view that kata-device-plugin serves.  The
//! holder of a node's NVSwitch fabric publishes the partition lists of Fabric
//! Manager.  This crate has the types generated from
//! `proto/kata/fabric/v1/fabric.proto`, the Publish client and server, and
//! the token helpers.
//!
//! In shared NVSwitch mode Fabric Manager in a Service VM activates GPU
//! partitions.  The plugin on the host has to advertise them but cannot read
//! Fabric Manager, so the fabric holder publishes the partition lists in one
//! call.  The plugin stores the last view until the next call or until a new
//! Allocate of the fabric.
//!
//! The serde names of the wire types are the field names of NVIDIA's `fmpm`
//! sample client (`partitionId`, `isActive`, `physicalId`), so the JSON
//! output of a client and the published message have one schema.  The
//! `fabric` module of pcilibs-rs resolves physical IDs to the PCI functions
//! of the host.

use std::fmt;

pub mod grpc;

pub mod v1 {
    //! The messages and the Publish client and server, generated from
    //! `proto/kata/fabric/v1/fabric.proto`.
    tonic::include_proto!("kata.fabric.v1");
}

/// The plugin sets this variable to the publish endpoint,
/// `http://<node ip>:<port>`, in the container that receives the fabric.  It
/// is absent when the plugin has no node address.
pub const ENDPOINT_ENV: &str = "KATA_FABRIC_VIEW_ENDPOINT";
/// The plugin sets this variable to the token in the same container.
pub const TOKEN_ENV: &str = "KATA_FABRIC_VIEW_TOKEN";
/// gRPC metadata key of the token on every call.
pub const TOKEN_METADATA_KEY: &str = "kata-fabric-view-token";

pub use v1::ViewUnit;

impl ViewUnit {
    /// The word used in the JSON form and in the logs.
    pub fn word(self) -> &'static str {
        match self {
            Self::Partition => "partition",
            Self::Gpu => "gpu",
        }
    }

    /// `None` for a word that names no unit.
    pub fn from_word(word: &str) -> Option<Self> {
        [Self::Partition, Self::Gpu]
            .into_iter()
            .find(|unit| unit.word() == word)
    }
}

/// serde for [`v1::FabricView::unit`].  A number without a [`ViewUnit`] fails
/// to serialize and an unknown word fails to deserialize, so a view from a
/// newer publisher is rejected whole.
mod unit_word {
    use serde::de::Error as _;
    use serde::ser::Error as _;
    use serde::{Deserialize, Deserializer, Serializer};

    use super::ViewUnit;

    pub fn serialize<S: Serializer>(unit: &i32, serializer: S) -> Result<S::Ok, S::Error> {
        let unit = ViewUnit::try_from(*unit).map_err(S::Error::custom)?;
        serializer.serialize_str(unit.word())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i32, D::Error> {
        let word = String::deserialize(deserializer)?;
        ViewUnit::from_word(&word)
            .map(i32::from)
            .ok_or_else(|| D::Error::custom(format!("unknown unit {word:?}")))
    }
}

/// The one-line log form of a view: the unit word, then each active partition
/// as `id x gpus`.  The publisher and the plugin print the same form, so the
/// two logs can be compared line by line.
impl fmt::Display for v1::FabricView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match ViewUnit::try_from(self.unit) {
            Ok(unit) => write!(f, "unit {},", unit.word())?,
            Err(_) => write!(f, "unit {},", self.unit)?,
        }
        f.write_str(" active partitions (id x gpus):")?;
        let mut active = self
            .partitions
            .iter()
            .flat_map(|list| list.partition_info.iter())
            .filter(|partition| partition.is_active)
            .peekable();
        if active.peek().is_none() {
            return f.write_str(" none");
        }
        for partition in active {
            write!(
                f,
                " {}x{}",
                partition.partition_id,
                partition.gpu_info.len()
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The partition table of a DGX NVL8 as Fabric Manager lists it.
    /// Partition 1 is the whole node, 2 and 3 are the halves, 4 to 7 the
    /// pairs and 8 to 15 the single GPUs.  Only partition 1 is active.
    const RUBIN: &str = include_str!("../testdata/dgx-rubin-nvl8-partitions.json");

    fn rubin_view(unit: ViewUnit) -> v1::FabricView {
        v1::FabricView {
            partitions: Some(serde_json::from_str(RUBIN).unwrap()),
            unsupported: None,
            unit: unit.into(),
        }
    }

    fn rubin_view_active(unit: ViewUnit, active: &[u32]) -> v1::FabricView {
        let mut view = rubin_view(unit);
        for p in &mut view.partitions.as_mut().unwrap().partition_info {
            p.is_active = active.contains(&p.partition_id);
        }
        view
    }

    #[test]
    fn a_view_prints_as_one_log_line() {
        assert_eq!(
            rubin_view(ViewUnit::Gpu).to_string(),
            "unit gpu, active partitions (id x gpus): 1x8"
        );
        assert_eq!(
            rubin_view_active(ViewUnit::Partition, &[2, 6, 14]).to_string(),
            "unit partition, active partitions (id x gpus): 2x4 6x2 14x1"
        );
        assert_eq!(
            v1::FabricView::default().to_string(),
            "unit partition, active partitions (id x gpus): none"
        );
        let unknown = v1::FabricView {
            unit: 7,
            ..Default::default()
        };
        assert_eq!(
            unknown.to_string(),
            "unit 7, active partitions (id x gpus): none"
        );
    }

    #[test]
    fn unit_words() {
        assert_eq!(ViewUnit::default(), ViewUnit::Partition);
        for unit in [ViewUnit::Partition, ViewUnit::Gpu] {
            assert_eq!(ViewUnit::from_word(unit.word()), Some(unit));
        }
        for word in ["", "GPU", "node"] {
            assert_eq!(ViewUnit::from_word(word), None, "{word:?}");
        }
    }

    #[test]
    fn a_view_with_an_unknown_json_unit_is_rejected() {
        let view: v1::FabricView = serde_json::from_str(r#"{"unit":"gpu"}"#).unwrap();
        assert_eq!(view.unit(), ViewUnit::Gpu);
        // A view without the field has the default unit.
        let view: v1::FabricView = serde_json::from_str("{}").unwrap();
        assert_eq!(view.unit(), ViewUnit::Partition);
        for json in [r#"{"unit":"GPU"}"#, r#"{"unit":""}"#, r#"{"unit":1}"#] {
            assert!(
                serde_json::from_str::<v1::FabricView>(json).is_err(),
                "{json}"
            );
        }
        let unknown = v1::FabricView {
            unit: 7,
            ..Default::default()
        };
        assert!(serde_json::to_string(&unknown).is_err());
    }

    #[test]
    fn json_keeps_fmpm_names() {
        let list: v1::PartitionList = serde_json::from_str(RUBIN).unwrap();
        assert_eq!(list.partition_info.len(), 15);
        assert_eq!(list.max_num_partitions, 15);
        let node = &list.partition_info[0];
        assert!(node.is_active);
        assert_eq!(
            node.gpu_info
                .iter()
                .map(|g| g.physical_id)
                .collect::<Vec<_>>(),
            [1, 2, 3, 4, 5, 6, 7, 8]
        );
        assert_eq!(node.gpu_info[0].num_nvlinks_available, 36);
        assert_eq!(node.gpu_info[0].nvlink_line_rate_mbps, 41000);

        let json = serde_json::to_value(rubin_view(ViewUnit::Gpu)).unwrap();
        let gpu = &json["partitions"]["partitionInfo"][0]["gpuInfo"][0];
        for key in [
            "physicalId",
            "uuid",
            "pciBusId",
            "numNvLinksAvailable",
            "maxNumNvLinks",
            "nvlinkLineRateMBps",
        ] {
            assert!(gpu.get(key).is_some(), "{key} missing: {gpu}");
        }
        assert_eq!(json["partitions"]["partitionInfo"][0]["isActive"], true);
        assert_eq!(json["unit"], "gpu");
        assert!(json["unsupported"].is_null());
    }
}
