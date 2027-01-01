# iceberg-catalog-glue 0.10.1, vendored

Apache Iceberg's Glue catalog for Rust (https://github.com/apache/iceberg-rust, `crates/catalog/glue`), as
published on crates.io at 0.10.1, under the Apache License 2.0 (LICENSE, NOTICE). The workspace patches
crates.io's copy with this one (`[patch.crates-io]` in the root Cargo.toml).

Modified for AmpUp Memory, in `src/schema.rs`: the published crate refuses to create or update a table with a
`timestamptz` column ("Conversion from Timestamptz is not supported"), and every memstore table has one. Here a
timestamp with a zone is written to Glue's column list as `timestamp`, as Iceberg Java's
`IcebergToGlueConverter` does. The column list only describes the table; readers take the schema from its
metadata file. The test module and dev-dependencies are dropped.

And in `src/catalog.rs` and `src/utils.rs`: a `database_prefix` property (`GLUE_CATALOG_PROP_DATABASE_PREFIX`) puts a
prefix on every Glue database name. Namespace `ns` is database `<prefix>ns`, only databases with the prefix are
listed, and every identifier handed back names the namespace without it. Two installs then keep their catalogs
apart in one account and region (`tools/deploy/aws/cloudformation`).

And in `src/catalog.rs`: loading a table Glue doesn't have (`EntityNotFoundException`) is a `TableNotFound` error, as the
other catalogs answer it, where the published crate answers `Unexpected`.

Drop this copy for the published crate once it maps `timestamptz`, can prefix database names and says `TableNotFound`.
