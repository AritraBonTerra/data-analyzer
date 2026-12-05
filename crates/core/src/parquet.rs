//! What a Parquet file's footer says about it: rows, row groups, codecs,
//! the writer and its key/value metadata. See [`Dataset::parquet_details`].
//!
//! [`Dataset::parquet_details`]: crate::Dataset::parquet_details

use anyhow::Result;
use duckdb::Connection;

/// Longest key/value metadata text kept; longer values are cut.
const MAX_VALUE_CHARS: usize = 200;

/// The footer details of a Parquet file, or the totals of a folder of them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParquetDetails {
    /// How many files were read: 1, or the files of a folder.
    pub files: u64,
    pub rows: u64,
    pub row_groups: u64,
    /// The codecs of the column chunks, like `ZSTD`, most bytes first.
    pub compression: Vec<String>,
    /// The column data's size on disk, compressed.
    pub compressed_bytes: u64,
    /// The program that wrote the file. `None` for a folder.
    pub created_by: Option<String>,
    /// The file's key/value metadata, in file order. Empty for a folder.
    pub key_values: Vec<KeyValue>,
}

/// One key/value metadata entry of a Parquet file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyValue {
    pub key: String,
    /// The value as text, cut at 200 characters with `…`. `None` for binary
    /// or encoded data such as `ARROW:schema` (not UTF-8, control characters
    /// other than tabs and line breaks, or long with no spaces), of which
    /// only the size shows.
    pub value: Option<String>,
    /// The value's full size.
    pub bytes: u64,
}

impl KeyValue {
    fn new(key: &[u8], value: &[u8]) -> Self {
        // Control characters, other than tabs and line breaks, mean binary
        // data; long text with no spaces is an encoded blob, not words to read.
        let value_text = std::str::from_utf8(value)
            .ok()
            .filter(|v| !v.contains(|c: char| c.is_control() && !matches!(c, '\t' | '\n' | '\r')))
            .filter(|v| v.chars().count() <= MAX_VALUE_CHARS || v.contains(char::is_whitespace))
            .map(|v| match v.char_indices().nth(MAX_VALUE_CHARS) {
                Some((cut, _)) => format!("{}…", &v[..cut]),
                None => v.to_string(),
            });
        Self {
            key: String::from_utf8_lossy(key).into_owned(),
            value: value_text,
            bytes: value.len() as u64,
        }
    }
}

/// Reads the footers of `files`, a DuckDB file list like `['/d/a.parquet']`;
/// a folder (`folder`) gets totals only.
pub(crate) fn details(conn: &Connection, files: &str, folder: bool) -> Result<ParquetDetails> {
    let (files_read, rows, row_groups, created_by) = conn.query_row(
        &format!(
            "SELECT count(*), sum(num_rows)::BIGINT, sum(num_row_groups)::BIGINT,
                    any_value(created_by)
             FROM parquet_file_metadata({files})"
        ),
        [],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        },
    )?;
    let mut stmt = conn.prepare(&format!(
        "SELECT compression, sum(total_compressed_size)::BIGINT AS bytes
         FROM parquet_metadata({files}) GROUP BY compression ORDER BY bytes DESC"
    ))?;
    let codecs = stmt
        .query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?))
        })?
        .collect::<duckdb::Result<Vec<_>>>()?;
    let key_values = if folder {
        Vec::new()
    } else {
        let mut stmt = conn.prepare(&format!(
            "SELECT key, value FROM parquet_kv_metadata({files})"
        ))?;
        stmt.query_map([], |r| {
            let (key, value): (Vec<u8>, Vec<u8>) = (r.get(0)?, r.get(1)?);
            Ok(KeyValue::new(&key, &value))
        })?
        .collect::<duckdb::Result<_>>()?
    };
    let count = |n: Option<i64>| n.unwrap_or(0).max(0) as u64;
    Ok(ParquetDetails {
        files: count(Some(files_read)),
        rows: count(rows),
        row_groups: count(row_groups),
        compressed_bytes: codecs.iter().map(|(_, bytes)| count(*bytes)).sum(),
        compression: codecs.into_iter().map(|(codec, _)| codec).collect(),
        created_by: created_by.filter(|_| !folder),
        key_values,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_values_show_only_their_size() {
        let text = KeyValue::new(b"k", b"two\tlines\r\n");
        assert_eq!(text.value.as_deref(), Some("two\tlines\r\n"));
        for binary in [&b"a\x01b"[..], b"\x1b[31mred", b"a\x7fb", b"\xff\xfe"] {
            let kv = KeyValue::new(b"k", binary);
            assert_eq!(
                (kv.value, kv.bytes),
                (None, binary.len() as u64),
                "{binary:?}"
            );
        }
    }
}
