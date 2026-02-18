mod db;
mod indexer;
mod retriever;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tracing::{debug, warn};

pub use retriever::ScoredMemory;

/// Categories of memories the agent can store.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum MemoryCategory {
    SessionSummary,
    Decision,
    Pattern,
    ErrorResolution,
    Preference,
}

impl MemoryCategory {
    pub fn as_str(&self) -> &str {
        match self {
            MemoryCategory::SessionSummary => "session_summary",
            MemoryCategory::Decision => "decision",
            MemoryCategory::Pattern => "pattern",
            MemoryCategory::ErrorResolution => "error_resolution",
            MemoryCategory::Preference => "preference",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "session_summary" => MemoryCategory::SessionSummary,
            "decision" => MemoryCategory::Decision,
            "pattern" => MemoryCategory::Pattern,
            "error_resolution" => MemoryCategory::ErrorResolution,
            "preference" => MemoryCategory::Preference,
            _ => MemoryCategory::Pattern, // default fallback
        }
    }
}

/// A single memory entry stored in the knowledge base.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub id: String,
    pub category: MemoryCategory,
    pub content: String,
    pub keywords: Vec<(String, f64)>,
    pub created_at: DateTime<Utc>,
    pub access_count: u32,
}

/// Persistent memory store backed by SQLite.
/// Each instance is scoped to a project directory.
pub struct MemoryStore {
    db_path: PathBuf,
    project_dir: String,
    max_memories: usize,
}

impl MemoryStore {
    /// Open (or create) a memory store for the given project directory.
    /// The database file is stored at the specified path (default: ~/.config/g3/memory.db).
    pub fn open(project_dir: &str, db_path: Option<&str>) -> Result<Self> {
        let db_path = if let Some(path) = db_path {
            PathBuf::from(path)
        } else {
            let config_dir = dirs::home_dir()
                .map(|mut p| {
                    p.push(".config");
                    p.push("g3");
                    p
                })
                .unwrap_or_else(|| PathBuf::from("."));
            std::fs::create_dir_all(&config_dir)?;
            config_dir.join("memory.db")
        };

        // Ensure the database is initialized
        let conn = db::init_db(&db_path)?;
        drop(conn);

        debug!("Memory store opened at {:?} for project {}", db_path, project_dir);

        Ok(Self {
            db_path,
            project_dir: project_dir.to_string(),
            max_memories: 500,
        })
    }

    /// Set the maximum number of memories per project.
    pub fn set_max_memories(&mut self, max: usize) {
        self.max_memories = max;
    }

    /// Store a new memory with the given category and content.
    /// Returns the ID of the stored memory.
    pub fn store(&self, category: MemoryCategory, content: &str) -> Result<String> {
        self.store_with_session(category, content, None)
    }

    /// Store a new memory with session ID tracking.
    pub fn store_with_session(
        &self,
        category: MemoryCategory,
        content: &str,
        session_id: Option<&str>,
    ) -> Result<String> {
        let id = uuid::Uuid::new_v4().to_string();
        let keywords = indexer::extract_keywords(content);

        let entry = MemoryEntry {
            id: id.clone(),
            category,
            content: content.to_string(),
            keywords,
            created_at: Utc::now(),
            access_count: 0,
        };

        let conn = db::init_db(&self.db_path)?;
        db::insert_memory(&conn, &entry, &self.project_dir, session_id)?;

        // Prune if over limit
        let pruned = db::prune_oldest(&conn, &self.project_dir, self.max_memories)?;
        if pruned > 0 {
            debug!("Pruned {} old memories to stay under limit", pruned);
        }

        debug!("Stored memory {} (category: {})", id, entry.category.as_str());
        Ok(id)
    }

    /// Search memories relevant to a query, returning up to `limit` results.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<MemoryEntry>> {
        let conn = db::init_db(&self.db_path)?;
        let all_memories = db::load_memories_for_project(&conn, &self.project_dir)?;

        let scored = retriever::search_memories(&all_memories, query, limit);

        // Touch accessed memories to update their access count
        for sm in &scored {
            if let Err(e) = db::touch_memory(&conn, &sm.entry.id) {
                warn!("Failed to update access count for memory {}: {}", sm.entry.id, e);
            }
        }

        Ok(scored.into_iter().map(|sm| sm.entry).collect())
    }

    /// List the most recent memories for this project.
    pub fn list_recent(&self, limit: usize) -> Result<Vec<MemoryEntry>> {
        let conn = db::init_db(&self.db_path)?;
        db::load_recent_memories(&conn, &self.project_dir, limit)
    }

    /// Delete a memory by ID.
    pub fn delete(&self, id: &str) -> Result<()> {
        let conn = db::init_db(&self.db_path)?;
        db::delete_memory(&conn, id)
    }

    /// Store a session summary memory.
    pub fn store_session_summary(&self, session_id: &str, summary: &str) -> Result<String> {
        self.store_with_session(MemoryCategory::SessionSummary, summary, Some(session_id))
    }
}

/// Format memories into a context string suitable for injecting into the agent's context.
pub fn format_memories_for_context(memories: &[MemoryEntry]) -> String {
    if memories.is_empty() {
        return String::new();
    }

    let mut parts = vec!["📝 Relevant memories from previous sessions:\n".to_string()];

    for (i, entry) in memories.iter().enumerate() {
        let category_label = match entry.category {
            MemoryCategory::SessionSummary => "Session Summary",
            MemoryCategory::Decision => "Decision",
            MemoryCategory::Pattern => "Pattern",
            MemoryCategory::ErrorResolution => "Error Resolution",
            MemoryCategory::Preference => "Preference",
        };

        parts.push(format!(
            "{}. [{}] {}\n",
            i + 1,
            category_label,
            entry.content,
        ));
    }

    parts.push("\nUse these memories to inform your approach. You can store new memories using the memory_store tool.".to_string());

    parts.join("")
}

/// Extract a brief session summary from a task result string.
/// Truncates to a reasonable length for storage.
pub fn extract_session_summary(task_result: &str) -> String {
    let trimmed = task_result.trim();
    if trimmed.is_empty() {
        return "Session completed with no summary.".to_string();
    }

    // Take up to 500 characters for the summary
    if trimmed.len() > 500 {
        format!("{}...", &trimmed[..497])
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn create_test_store() -> (MemoryStore, TempDir) {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("test_memory.db");
        let store =
            MemoryStore::open("/test/project", Some(db_path.to_str().unwrap())).unwrap();
        (store, tmp)
    }

    #[test]
    fn test_store_and_search() {
        let (store, _tmp) = create_test_store();

        store
            .store(
                MemoryCategory::Decision,
                "We decided to use SQLite for the memory backend because it's lightweight and local",
            )
            .unwrap();

        store
            .store(
                MemoryCategory::Pattern,
                "The project uses cargo workspaces with multiple crates",
            )
            .unwrap();

        let results = store.search("SQLite database backend", 5).unwrap();
        assert!(!results.is_empty());
        assert!(results[0].content.contains("SQLite"));
    }

    #[test]
    fn test_store_and_list_recent() {
        let (store, _tmp) = create_test_store();

        store
            .store(MemoryCategory::Decision, "first memory")
            .unwrap();
        store
            .store(MemoryCategory::Pattern, "second memory")
            .unwrap();
        store
            .store(MemoryCategory::Preference, "third memory")
            .unwrap();

        let recent = store.list_recent(2).unwrap();
        assert_eq!(recent.len(), 2);
        // Most recent first
        assert_eq!(recent[0].content, "third memory");
    }

    #[test]
    fn test_delete() {
        let (store, _tmp) = create_test_store();

        let id = store
            .store(MemoryCategory::Decision, "to be deleted")
            .unwrap();

        store.delete(&id).unwrap();

        let recent = store.list_recent(10).unwrap();
        assert!(recent.is_empty());
    }

    #[test]
    fn test_store_session_summary() {
        let (store, _tmp) = create_test_store();

        let id = store
            .store_session_summary("session-123", "Implemented memory feature with SQLite backend")
            .unwrap();

        let recent = store.list_recent(10).unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].id, id);
        assert_eq!(recent[0].category, MemoryCategory::SessionSummary);
    }

    #[test]
    fn test_format_memories_for_context() {
        let memories = vec![
            MemoryEntry {
                id: "1".to_string(),
                category: MemoryCategory::Decision,
                content: "Use SQLite for storage".to_string(),
                keywords: vec![],
                created_at: Utc::now(),
                access_count: 0,
            },
            MemoryEntry {
                id: "2".to_string(),
                category: MemoryCategory::Preference,
                content: "User prefers concise output".to_string(),
                keywords: vec![],
                created_at: Utc::now(),
                access_count: 0,
            },
        ];

        let text = format_memories_for_context(&memories);
        assert!(text.contains("Decision"));
        assert!(text.contains("Use SQLite for storage"));
        assert!(text.contains("Preference"));
        assert!(text.contains("User prefers concise output"));
    }

    #[test]
    fn test_format_memories_empty() {
        let text = format_memories_for_context(&[]);
        assert!(text.is_empty());
    }

    #[test]
    fn test_extract_session_summary_truncation() {
        let long_text = "x".repeat(600);
        let summary = extract_session_summary(&long_text);
        assert!(summary.len() <= 503); // 500 + "..."
        assert!(summary.ends_with("..."));
    }

    #[test]
    fn test_extract_session_summary_empty() {
        let summary = extract_session_summary("");
        assert_eq!(summary, "Session completed with no summary.");
    }

    #[test]
    fn test_max_memories_pruning() {
        let (mut store, _tmp) = create_test_store();
        store.set_max_memories(3);

        for i in 0..5 {
            store
                .store(MemoryCategory::Decision, &format!("memory {}", i))
                .unwrap();
        }

        let all = store.list_recent(100).unwrap();
        assert!(all.len() <= 3);
    }

    #[test]
    fn test_category_roundtrip() {
        let categories = vec![
            MemoryCategory::SessionSummary,
            MemoryCategory::Decision,
            MemoryCategory::Pattern,
            MemoryCategory::ErrorResolution,
            MemoryCategory::Preference,
        ];

        for cat in categories {
            let s = cat.as_str();
            let restored = MemoryCategory::from_str(s);
            assert_eq!(cat, restored);
        }
    }
}
