use std::fs::ReadDir;
use std::io;
use std::path::{Path, PathBuf};

/// The file formats Data Analyzer can open, detected from the file name.
/// A folder of Parquet files is [`FileKind::Parquet`] too.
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
    /// except for DuckDB files, which can't be read compressed. A folder
    /// with visible Parquet files in it, at any depth, is Parquet.
    pub fn detect(path: &Path) -> Option<Self> {
        if path.is_dir() {
            // Only deciding the kind: unreadable spots are left to the open.
            return parquet_files(path)
                .any(|f| f.is_ok())
                .then_some(Self::Parquet);
        }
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

/// The visible Parquet files under `dir`, at any depth, found lazily in no
/// set order: names ending `.parquet` or `.pq` in any case that are files or
/// links to files. Hidden files and folders (starting with `.`) are skipped,
/// folder links aren't followed, and links whose target is gone are skipped.
/// A folder, entry or link target that can't be read is an error naming its
/// path, and the walk goes on after it.
pub(crate) fn parquet_files(dir: &Path) -> impl Iterator<Item = io::Result<PathBuf>> {
    let mut stack = vec![dir.to_path_buf()];
    let mut entries: Option<(PathBuf, ReadDir)> = None;
    std::iter::from_fn(move || {
        loop {
            let Some((folder, entry)) = entries
                .as_mut()
                .and_then(|(folder, e)| Some((folder.as_path(), e.next()?)))
            else {
                let folder = stack.pop()?;
                match std::fs::read_dir(&folder) {
                    Ok(e) => entries = Some((folder, e)),
                    Err(e) => {
                        entries = None;
                        return Some(Err(cant_read(&folder, e)));
                    }
                }
                continue;
            };
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => return Some(Err(cant_read(folder, e))),
            };
            let name = entry.file_name();
            let name = name.to_string_lossy().to_ascii_lowercase();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(e) => return Some(Err(cant_read(&path, e))),
            };
            if kind.is_dir() {
                stack.push(path);
            } else if name.ends_with(".parquet") || name.ends_with(".pq") {
                if kind.is_file() {
                    return Some(Ok(path));
                }
                if kind.is_symlink() {
                    match std::fs::metadata(&path) {
                        Ok(target) if target.is_file() => return Some(Ok(path)),
                        // A link to a folder, or one whose target is gone.
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Some(Err(cant_read(&path, e))),
                    }
                }
            }
        }
    })
}

/// `err` with the path it happened at, as "can't read <path>: <err>".
fn cant_read(path: &Path, err: io::Error) -> io::Error {
    io::Error::new(err.kind(), format!("can't read {}: {err}", path.display()))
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
