use std::path::Path;

/// The file formats Data Analyzer can open, detected from the file name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileKind {
    Csv,
    Tsv,
    Parquet,
    Json,
    NdJson,
    Excel,
    /// A DuckDB database file. Its tables and views are its parts.
    Database,
}

impl FileKind {
    /// Every extension we accept, for open dialogs and drag-and-drop filters.
    pub const EXTENSIONS: &[&str] = &[
        "csv", "tsv", "tab", "txt", "psv", "parquet", "pq", "json", "ndjson", "jsonl", "xlsx",
        "xlsm", "xlsb", "xls", "ods", "duckdb", "ddb", "gz", "zst",
    ];

    /// Detects the kind from the extension, looking through `.gz`/`.zst`
    /// except for DuckDB files, which can't be read compressed.
    pub fn detect(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_str()?.to_ascii_lowercase();
        let inner = name
            .strip_suffix(".gz")
            .or_else(|| name.strip_suffix(".zst"));
        Some(match inner.unwrap_or(&name).rsplit_once('.')?.1 {
            "csv" | "txt" | "psv" | "dat" => Self::Csv,
            "tsv" | "tab" => Self::Tsv,
            "parquet" | "pq" => Self::Parquet,
            "json" => Self::Json,
            "ndjson" | "jsonl" => Self::NdJson,
            "xlsx" | "xlsm" | "xlsb" | "xls" | "ods" => Self::Excel,
            "duckdb" | "ddb" if inner.is_none() => Self::Database,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Csv => "CSV",
            Self::Tsv => "TSV",
            Self::Parquet => "Parquet",
            Self::Json => "JSON",
            Self::NdJson => "NDJSON",
            Self::Excel => "Excel",
            Self::Database => "DuckDB",
        }
    }

    /// Whether opening shows a streamed preview first and loads the full file in
    /// the background. Parquet and DuckDB files are fast to query in place,
    /// and Excel is read whole by calamine, so none of them needs it.
    pub fn needs_materialize(self) -> bool {
        matches!(self, Self::Csv | Self::Tsv | Self::Json | Self::NdJson)
    }

    /// Whether the file stores its column types, so text columns are left as
    /// they are rather than read as numbers or dates.
    pub fn is_typed(self) -> bool {
        matches!(self, Self::Parquet | Self::Database)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_by_extension() {
        let cases = [
            ("a.csv", Some(FileKind::Csv)),
            ("A.CSV", Some(FileKind::Csv)),
            ("a.csv.gz", Some(FileKind::Csv)),
            ("a.tsv", Some(FileKind::Tsv)),
            ("a.parquet", Some(FileKind::Parquet)),
            ("a.jsonl", Some(FileKind::NdJson)),
            ("a.json", Some(FileKind::Json)),
            ("a.xls", Some(FileKind::Excel)),
            ("a.xlsx", Some(FileKind::Excel)),
            ("a.duckdb", Some(FileKind::Database)),
            ("a.DDB", Some(FileKind::Database)),
            ("a.ddb.gz", None),
            ("a.png", None),
            ("noext", None),
        ];
        for (name, want) in cases {
            assert_eq!(FileKind::detect(Path::new(name)), want, "{name}");
        }
    }
}
