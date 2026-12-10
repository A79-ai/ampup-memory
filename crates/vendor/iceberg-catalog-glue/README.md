# iceberg-catalog-glue 0.10.1, vendored

Apache Iceberg's Glue catalog for Rust (https://github.com/apache/iceberg-rust, `crates/catalog/glue`), as
published on crates.io at 0.10.1, under the Apache License 2.0 (LICENSE, NOTICE). The workspace patches
crates.io's copy with this one (`[patch.crates-io]` in the root Cargo.toml).

Modified for AmpUp Memory, in `src/schema.rs` only: the published crate refuses to create or update a table with a
`timestamptz` column ("Conversion from Timestamptz is not supported"), and every memstore table has one. Here a
timestamp with a zone is written to Glue's column list as `timestamp`, as Iceberg Java's
`IcebergToGlueConverter` does. The column list only describes the table; readers take the schema from its
metadata file. The test module and dev-dependencies are dropped.

Drop this copy for the published crate once it maps `timestamptz`.
