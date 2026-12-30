//! The CLI's integration tests, driving the shipped binary. They are one test
//! binary, so that they share `common` and an unused helper is a warning. Add
//! a new file here as a module.

mod common;

mod authorship;
mod autodeclare;
mod coercion;
mod constraints_at_save;
mod empty_cells;
mod exit_codes;
mod export;
mod import;
mod index;
mod json_values;
mod messages;
mod parallel_edges;
mod params;
mod property_types;
mod rel_type_required;
mod repeats;
mod scheduled_import;
mod schema_apply;
mod shell;
mod surrogate_import;
mod surrogate_mint;
mod trojan_source;
mod whole_graph;
mod zero_width;
