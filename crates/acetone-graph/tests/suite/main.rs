//! The graph crate's integration tests. They are one test binary, so that they
//! share `common` and an unused helper is a warning. Add a new file here as a
//! module. `tests/index_alloc.rs` is apart because it replaces the allocator.

mod common;

mod anchor_upkeep;
mod at_resolution;
mod attach;
mod authorship;
mod blame;
mod cell_merge_integration;
mod co_tenant;
mod commit_messages;
mod conflict_resolution;
mod constraints_at_save;
mod constraints_every_label;
mod damaged_objects;
mod derived_maps;
mod derived_maps_prop;
mod diff_prop;
mod discard;
mod edge_symmetry;
mod floats;
mod format_versions;
mod fsck;
mod gc;
mod import;
mod import_curation_merge;
mod index;
mod index_prop;
mod key_declaration;
mod label_scan_prop;
mod lifecycle;
mod merge_commit;
mod merge_criss_cross;
mod merge_discriminator;
mod merge_lifecycle;
mod merge_manifests;
mod merge_regime;
mod merge_resolution_validation;
mod merge_stale_key;
mod merge_undeclared_type;
mod merge_validation;
mod merge_wrapper;
mod migrate;
mod migrate_safety;
mod nulls;
mod property_types;
mod reader_isolation;
mod referential_integrity;
mod rel_type_required;
mod repository;
mod rewrite_guards;
mod shared_branch;
mod surrogate_import;
mod tags;
mod undecodable_records;
