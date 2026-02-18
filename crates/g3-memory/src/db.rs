use anyhow::Result;
use rusqlite::{params, Connection};
use std::path::Path;

use crate::{MemoryCategory, MemoryEntry};

/// Initialize the SQLite database with required schema.
pub fn init_db(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path)?;

    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS memories (
            id TEXT PRIMARY KEY,
            project_dir TEXT NOT NULL,
            category TEXT NOT NULL,
            content TEXT NOT NULL,
            keywords TEXT NOT NULL,
            created_at TEXT NOT NULL,
            last_accessed_at TEXT NOT NULL,
            access_count INTEGER DEFAULT 0,
            source_session_id TEXT
        );

        CREATE INDEX IF NOT EXISTS idx_memories_project ON memories(project_dir);
        CREATE INDEX IF NOT EXISTS idx_memories_category ON memories(project_dir, category);

        CREATE TABLE IF NOT EXISTS memory_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        ",
    )?;

    Ok(conn)
}

/// Insert a new memory into the database.
pub fn insert_memory(
    conn: &Connection,
    entry: &MemoryEntry,
    project_dir: &str,
    session_id: Option<&str>,
) -> Result<()> {
    let keywords_json = serde_json::to_string(&entry.keywords)?;
    let category_str = entry.category.as_str();
    let created_at = entry.created_at.to_rfc3339();
    let last_accessed_at = created_at.clone();

    conn.execute(
        "INSERT INTO memories (id, project_dir, category, content, keywords, created_at, last_accessed_at, access_count, source_session_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            entry.id,
            project_dir,
            category_str,
            entry.content,
            keywords_json,
            created_at,
            last_accessed_at,
            entry.access_count,
            session_id,
        ],
    )?;

    Ok(())
}

/// Load all memories for a given project directory.
pub fn load_memories_for_project(
    conn: &Connection,
    project_dir: &str,
) -> Result<Vec<MemoryEntry>> {
    let mut stmt = conn.prepare(
        "SELECT id, category, content, keywords, created_at, access_count
         FROM memories WHERE project_dir = ?1
         ORDER BY created_at DESC",
    )?;

    let entries = stmt
        .query_map(params![project_dir], |row| {
            let id: String = row.get(0)?;
            let category_str: String = row.get(1)?;
            let content: String = row.get(2)?;
            let keywords_json: String = row.get(3)?;
            let created_at_str: String = row.get(4)?;
            let access_count: u32 = row.get(5)?;

            Ok((
                id,
                category_str,
                content,
                keywords_json,
                created_at_str,
                access_count,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut memories = Vec::new();
    for (id, category_str, content, keywords_json, created_at_str, access_count) in entries {
        let category = MemoryCategory::from_str(&category_str);
        let keywords: Vec<(String, f64)> =
            serde_json::from_str(&keywords_json).unwrap_or_default();
        let created_at = chrono::DateTime::parse_from_rfc3339(&created_at_str)
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .unwrap_or_else(|_| chrono::Utc::now());

        memories.push(MemoryEntry {
            id,
            category,
            content,
            keywords,
            created_at,
            access_count,
        });
    }

    Ok(memories)
}

/// Load the N most recent memories for a project.
pub fn load_recent_memories(
    conn: &Connection,
    project_dir: &str,
    limit: usize,
) -> Result<Vec<MemoryEntry>> {
    let mut stmt = conn.prepare(
        "SELECT id, category, content, keywords, created_at, access_count
         FROM memories WHERE project_dir = ?1
         ORDER BY created_at DESC LIMIT ?2",
    )?;

    let entries = stmt
        .query_map(params![project_dir, limit as i64], |row| {
            let id: String = row.get(0)?;
            let category_str: String = row.get(1)?;
            let content: String = row.get(2)?;
            let keywords_json: String = row.get(3)?;
            let created_at_str: String = row.get(4)?;
            let access_count: u32 = row.get(5)?;

            Ok((
                id,
                category_str,
                content,
                keywords_json,
                created_at_str,
                access_count,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut memories = Vec::new();
    for (id, category_str, content, keywords_json, created_at_str, access_count) in entries {
        let category = MemoryCategory::from_str(&category_str);
        let keywords: Vec<(String, f64)> =
            serde_json::from_str(&keywords_json).unwrap_or_default();
        let created_at = chrono::DateTime::parse_from_rfc3339(&created_at_str)
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .unwrap_or_else(|_| chrono::Utc::now());

        memories.push(MemoryEntry {
            id,
            category,
            content,
            keywords,
            created_at,
            access_count,
        });
    }

    Ok(memories)
}

/// Update the last_accessed_at and access_count for a memory.
pub fn touch_memory(conn: &Connection, memory_id: &str) -> Result<()> {
    let now = chrono::Utc::now().to_rfc3339();
    conn.execute(
        "UPDATE memories SET last_accessed_at = ?1, access_count = access_count + 1 WHERE id = ?2",
        params![now, memory_id],
    )?;
    Ok(())
}

/// Delete a memory by ID.
pub fn delete_memory(conn: &Connection, memory_id: &str) -> Result<()> {
    conn.execute("DELETE FROM memories WHERE id = ?1", params![memory_id])?;
    Ok(())
}

/// Count memories for a project.
pub fn count_memories(conn: &Connection, project_dir: &str) -> Result<usize> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM memories WHERE project_dir = ?1",
        params![project_dir],
        |row| row.get(0),
    )?;
    Ok(count as usize)
}

/// Delete the oldest memories to stay under the limit.
pub fn prune_oldest(conn: &Connection, project_dir: &str, max_count: usize) -> Result<usize> {
    let current = count_memories(conn, project_dir)?;
    if current <= max_count {
        return Ok(0);
    }

    let to_delete = current - max_count;
    conn.execute(
        "DELETE FROM memories WHERE id IN (
            SELECT id FROM memories WHERE project_dir = ?1
            ORDER BY last_accessed_at ASC LIMIT ?2
        )",
        params![project_dir, to_delete as i64],
    )?;

    Ok(to_delete)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    fn test_db() -> (Connection, String) {
        let tmp = NamedTempFile::new().unwrap();
        let path = tmp.path().to_path_buf();
        // Keep the file alive by leaking the handle (test only)
        std::mem::forget(tmp);
        let conn = init_db(&path).unwrap();
        (conn, path.to_string_lossy().to_string())
    }

    #[test]
    fn test_init_db() {
        let (conn, _) = test_db();
        // Verify tables exist
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='memories'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn test_insert_and_load() {
        let (conn, _) = test_db();
        let entry = MemoryEntry {
            id: "test-1".to_string(),
            category: MemoryCategory::Decision,
            content: "Use SQLite for storage".to_string(),
            keywords: vec![("sqlite".to_string(), 1.0), ("storage".to_string(), 0.8)],
            created_at: chrono::Utc::now(),
            access_count: 0,
        };

        insert_memory(&conn, &entry, "/test/project", None).unwrap();

        let memories = load_memories_for_project(&conn, "/test/project").unwrap();
        assert_eq!(memories.len(), 1);
        assert_eq!(memories[0].content, "Use SQLite for storage");
    }

    #[test]
    fn test_delete_memory() {
        let (conn, _) = test_db();
        let entry = MemoryEntry {
            id: "test-del".to_string(),
            category: MemoryCategory::Pattern,
            content: "to be deleted".to_string(),
            keywords: vec![],
            created_at: chrono::Utc::now(),
            access_count: 0,
        };

        insert_memory(&conn, &entry, "/test/project", None).unwrap();
        assert_eq!(count_memories(&conn, "/test/project").unwrap(), 1);

        delete_memory(&conn, "test-del").unwrap();
        assert_eq!(count_memories(&conn, "/test/project").unwrap(), 0);
    }

    #[test]
    fn test_touch_memory() {
        let (conn, _) = test_db();
        let entry = MemoryEntry {
            id: "test-touch".to_string(),
            category: MemoryCategory::Preference,
            content: "prefers dark mode".to_string(),
            keywords: vec![],
            created_at: chrono::Utc::now(),
            access_count: 0,
        };

        insert_memory(&conn, &entry, "/test/project", None).unwrap();
        touch_memory(&conn, "test-touch").unwrap();

        let memories = load_memories_for_project(&conn, "/test/project").unwrap();
        assert_eq!(memories[0].access_count, 1);
    }

    #[test]
    fn test_prune_oldest() {
        let (conn, _) = test_db();

        for i in 0..5 {
            let entry = MemoryEntry {
                id: format!("prune-{}", i),
                category: MemoryCategory::Decision,
                content: format!("memory {}", i),
                keywords: vec![],
                created_at: chrono::Utc::now(),
                access_count: 0,
            };
            insert_memory(&conn, &entry, "/test/project", None).unwrap();
        }

        assert_eq!(count_memories(&conn, "/test/project").unwrap(), 5);

        let pruned = prune_oldest(&conn, "/test/project", 3).unwrap();
        assert_eq!(pruned, 2);
        assert_eq!(count_memories(&conn, "/test/project").unwrap(), 3);
    }
}
