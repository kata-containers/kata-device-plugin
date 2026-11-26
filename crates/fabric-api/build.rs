// The wire types derive serde with the field names of fmpm, so the JSON
// output of a client and the published message have one schema.  The shell
// snippets of the HGX guide read both.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    tonic_prost_build::configure()
        .build_server(true)
        .build_client(true)
        .type_attribute(
            ".kata.fabric.v1",
            "#[derive(serde::Serialize, serde::Deserialize)]",
        )
        .type_attribute(".kata.fabric.v1", "#[serde(rename_all = \"camelCase\")]")
        .field_attribute(
            ".kata.fabric.v1.PartitionGpu.num_nvlinks_available",
            "#[serde(rename = \"numNvLinksAvailable\")]",
        )
        .field_attribute(
            ".kata.fabric.v1.PartitionGpu.max_num_nvlinks",
            "#[serde(rename = \"maxNumNvLinks\")]",
        )
        .field_attribute(
            ".kata.fabric.v1.PartitionGpu.nvlink_line_rate_mbps",
            "#[serde(rename = \"nvlinkLineRateMBps\")]",
        )
        // prost holds an enum field as i32; the JSON carries the word.
        .field_attribute(
            ".kata.fabric.v1.FabricView.unit",
            "#[serde(default, with = \"crate::unit_word\")]",
        )
        .compile_protos(&["proto/kata/fabric/v1/fabric.proto"], &["proto"])?;
    Ok(())
}
