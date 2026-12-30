//! The file that makes a whole-graph export describe itself (ADR-0111):
//! [`FILE`], beside the tables, holds the schema, the format, and what each
//! table's columns mean. `export` writes it and `import <dir>` reads it.

use std::path::{Component, Path, PathBuf};

use acetone_core::model::schema::SchemaEntry;
use anyhow::{Context, Result, bail};
use serde_json::{Value as Json, json};

use crate::commands::{
    check_keys, decode_schema, obj, parse_refusing_duplicate_keys, read_schema_document,
    required_str, schema_document, string_list,
};
use crate::import::{EndpointSpec, Mapping};

/// Its name in the directory of the export.
pub(crate) const FILE: &str = "acetone-export.json";

/// The version of its layout. A reader refuses any other.
const VERSION: u64 = 1;

pub(crate) struct Manifest {
    /// The format of every table: `csv`, `json` or `ndjson`.
    pub(crate) format: String,
    /// Whether text was changed for a spreadsheet, so that the tables do not
    /// read back as they were.
    pub(crate) spreadsheet: bool,
    pub(crate) schema: Vec<SchemaEntry>,
    /// Each table's place under the export, with `/` between names, and how
    /// its rows map to the graph.
    pub(crate) tables: Vec<(String, Mapping)>,
}

/// What the columns of a table mean, for the manifest and for the daemon's
/// `table` frames. A property has its own name, so only the others are named.
pub(crate) fn describe(mapping: &Mapping) -> serde_json::Map<String, Json> {
    let end = |end: &EndpointSpec| json!({"label": end.label, "columns": end.fields});
    let mut out = serde_json::Map::new();
    match mapping {
        Mapping::Node { label, labels } => {
            out.insert("label".to_owned(), json!(label));
            out.extend(labels.iter().map(|c| ("labels".to_owned(), json!(c))));
        }
        Mapping::Edge {
            rtype,
            from,
            to,
            disc,
        } => {
            out.insert("type".to_owned(), json!(rtype));
            out.insert("from".to_owned(), end(from));
            out.insert("to".to_owned(), end(to));
            out.extend(disc.iter().map(|c| ("disc".to_owned(), json!(c))));
        }
    }
    out
}

impl Manifest {
    pub(crate) fn render(&self) -> String {
        let section = |nodes: bool| -> Vec<Json> {
            self.tables
                .iter()
                .filter(|(_, mapping)| matches!(mapping, Mapping::Node { .. }) == nodes)
                .map(|(file, mapping)| {
                    let mut entry = describe(mapping);
                    entry.insert("file".to_owned(), json!(file));
                    Json::Object(entry)
                })
                .collect()
        };
        let doc = json!({
            "acetone_export": VERSION,
            "format": self.format,
            "spreadsheet": self.spreadsheet,
            "schema": schema_document(&self.schema),
            "nodes": section(true),
            "relationships": section(false),
        });
        let text = serde_json::to_string_pretty(&doc).expect("json");
        crate::json::escape_residual_controls(&text) + "\n"
    }

    /// Read the manifest of the export in `dir`, and its text.
    pub(crate) fn read(dir: &Path) -> Result<(Self, String)> {
        let path = dir.join(FILE);
        let what = path.display().to_string();
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!(
                "{} is a directory with no {FILE}, so it is not a complete whole-graph \
                 export; import one of its tables by naming the file",
                dir.display()
            ),
            Err(e) => return Err(e).with_context(|| format!("reading {what}")),
        };
        let text = read_schema_document(file, &what)?;
        let manifest = Self::parse(&text).with_context(|| format!("reading {what}"))?;
        Ok((manifest, text))
    }

    fn parse(text: &str) -> Result<Self> {
        let doc = parse_refusing_duplicate_keys(text)?;
        let what = "the export's description";
        let root = obj(&doc, what)?;
        match root.get("acetone_export").and_then(Json::as_u64) {
            Some(VERSION) => {}
            Some(version) => bail!(
                "the export has layout version {version}, and this acetone reads version {VERSION}"
            ),
            None => bail!("{what} has no \"acetone_export\" version"),
        }
        check_keys(
            root,
            &[
                "acetone_export",
                "format",
                "spreadsheet",
                "schema",
                "nodes",
                "relationships",
            ],
            what,
        )?;
        let entries = |key: &str| -> Result<&Vec<Json>> {
            root.get(key)
                .and_then(Json::as_array)
                .with_context(|| format!("{what} needs a list {key:?}"))
        };
        let column = |map: &serde_json::Map<String, Json>, key: &str| match map.get(key) {
            None => Ok(None),
            Some(_) => required_str(map, key, "a table").map(|c| Some(c.to_owned())),
        };
        // Nodes first, because a relationship must come after its nodes.
        let mut tables = Vec::new();
        for entry in entries("nodes")? {
            let map = obj(entry, "a node table")?;
            check_keys(map, &["file", "label", "labels"], "a node table")?;
            let mapping = Mapping::Node {
                label: required_str(map, "label", "a node table")?.to_owned(),
                labels: column(map, "labels")?,
            };
            tables.push((
                required_str(map, "file", "a node table")?.to_owned(),
                mapping,
            ));
        }
        for entry in entries("relationships")? {
            let what = "a relationship table";
            let map = obj(entry, what)?;
            check_keys(map, &["file", "type", "from", "to", "disc"], what)?;
            let end = |key: &str| -> Result<EndpointSpec> {
                let end = map
                    .get(key)
                    .with_context(|| format!("{what} needs {key:?}"))?;
                let end = obj(end, key)?;
                check_keys(end, &["label", "columns"], key)?;
                Ok(EndpointSpec {
                    label: required_str(end, "label", key)?.to_owned(),
                    fields: string_list(end.get("columns"), &format!("{key}.columns"))?,
                })
            };
            let mapping = Mapping::Edge {
                rtype: required_str(map, "type", what)?.to_owned(),
                from: end("from")?,
                to: end("to")?,
                disc: column(map, "disc")?,
            };
            tables.push((required_str(map, "file", what)?.to_owned(), mapping));
        }
        Ok(Manifest {
            format: required_str(root, "format", what)?.to_owned(),
            spreadsheet: root
                .get("spreadsheet")
                .and_then(Json::as_bool)
                .with_context(|| format!("{what} needs \"spreadsheet\", true or false"))?,
            schema: decode_schema(
                root.get("schema")
                    .with_context(|| format!("{what} needs a \"schema\""))?,
            )?,
            tables,
        })
    }
}

/// The file `name` of the export in `dir`. The manifest may come from anyone,
/// so a name that leaves the directory, by its parts or by a link, is refused,
/// and so is anything but a file.
pub(crate) fn table_path(dir: &Path, name: &str) -> Result<PathBuf> {
    let inside = !name.is_empty()
        && Path::new(name)
            .components()
            .all(|part| matches!(part, Component::Normal(_)));
    if !inside {
        bail!("the export names a table outside its directory: {name:?}");
    }
    let real = |path: &Path| {
        path.canonicalize()
            .with_context(|| format!("opening the table {name:?} of the export"))
    };
    let path = real(&dir.join(name))?;
    if !path.starts_with(real(dir)?) {
        bail!("the export names a table outside its directory: {name:?}");
    }
    if !path.is_file() {
        bail!("the table {name:?} of the export is not a file");
    }
    Ok(path)
}
