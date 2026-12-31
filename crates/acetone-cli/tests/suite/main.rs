//! The CLI's integration tests, driving the shipped binary. They are one test
//! binary, so that they share `common` and an unused helper is a warning. Add
//! a new file here as a module.

mod common;

mod authorship;
mod autodeclare;
mod cli;
mod co_tenant_cli;
mod coercion;
mod constraints_at_save;
mod empty_cells;
mod error_messages;
mod exit_codes;
mod export;
mod help_promises;
mod help_snapshots;
mod hostile_text;
mod import;
mod index;
mod json_values;
mod key_types;
mod label_without_key;
mod messages;
mod parallel_edges;
mod params;
mod phrase_rel_types;
mod property_types;
mod rel_type_required;
mod repeats;
mod repo_discovery;
mod scheduled_import;
mod schema_apply;
mod serve;
mod shell;
mod sizes;
mod surrogate_import;
mod surrogate_mint;
mod trojan_source;
mod whole_graph;
mod zero_width;
