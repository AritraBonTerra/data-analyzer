//! The SQL drawer's History: queries that ran without error, newest first,
//! shared by every window and persisted as JSON beside the recent files.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// How many queries the history remembers.
const CAPACITY: usize = 100;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SqlHistory {
    /// Newest first, each query once.
    pub queries: Vec<String>,
}

impl SqlHistory {
    /// Reads the history from `file`, or starts empty if it's missing or unreadable.
    pub fn load(file: &Path) -> Self {
        std::fs::read(file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Writes the history to `file` by way of a temporary file beside it,
    /// so a write cut short leaves the old history whole.
    pub fn save(&self, file: &Path) -> anyhow::Result<()> {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let temp = file.with_extension("json.tmp");
        std::fs::write(&temp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&temp, file)?;
        Ok(())
    }

    /// Moves `sql`, trimmed, to the front, dropping an earlier copy and the
    /// oldest beyond capacity. Blank text is ignored.
    pub fn push(&mut self, sql: &str) {
        let sql = sql.trim();
        if sql.is_empty() {
            return;
        }
        self.queries.retain(|q| q != sql);
        self.queries.insert(0, sql.to_string());
        self.queries.truncate(CAPACITY);
    }
}

/// App-wide history: loaded once at startup and saved after every change.
pub struct HistoryStore {
    pub history: SqlHistory,
    file: PathBuf,
}

impl gpui_kit::Global for HistoryStore {}

impl HistoryStore {
    pub fn load(file: PathBuf) -> Self {
        Self {
            history: SqlHistory::load(&file),
            file,
        }
    }

    /// Records a query that ran and writes the history back to disk.
    pub fn push(&mut self, sql: &str) {
        self.history.push(sql);
        if let Err(err) = self.history.save(&self.file) {
            eprintln!("couldn't save SQL history: {err:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_dedups_trims_and_caps() {
        let mut history = SqlHistory::default();
        for i in 0..120 {
            history.push(&format!("SELECT {i}"));
        }
        assert_eq!(history.queries.len(), CAPACITY);
        assert_eq!(history.queries[0], "SELECT 119");
        assert_eq!(history.queries[CAPACITY - 1], "SELECT 20");

        history.push("  SELECT 50\n");
        assert_eq!(history.queries[0], "SELECT 50");
        assert_eq!(
            history.queries.iter().filter(|q| *q == "SELECT 50").count(),
            1
        );
        assert_eq!(history.queries.len(), CAPACITY);

        history.push("   ");
        assert_eq!(history.queries[0], "SELECT 50");
    }

    #[test]
    fn round_trips_through_json() {
        let dir = std::env::temp_dir().join(format!("da-history-{}", std::process::id()));
        let file = dir.join("nested/sql_history.json");
        let mut store = HistoryStore::load(file.clone());
        assert_eq!(store.history, SqlHistory::default());
        store.push("SELECT 1");
        store.push("SELECT 2");
        assert_eq!(
            HistoryStore::load(file).history.queries,
            ["SELECT 2", "SELECT 1"]
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
