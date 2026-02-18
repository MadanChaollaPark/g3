use crate::indexer::{cosine_similarity, extract_keywords};
use crate::MemoryEntry;

/// A scored memory result from a search query.
#[derive(Debug)]
pub struct ScoredMemory {
    pub entry: MemoryEntry,
    pub score: f64,
}

/// Search memories by query, returning top results ranked by cosine similarity.
pub fn search_memories(
    memories: &[MemoryEntry],
    query: &str,
    limit: usize,
) -> Vec<ScoredMemory> {
    let query_keywords = extract_keywords(query);
    if query_keywords.is_empty() {
        return Vec::new();
    }

    let mut scored: Vec<ScoredMemory> = memories
        .iter()
        .map(|entry| {
            let similarity = cosine_similarity(&query_keywords, &entry.keywords);
            // Boost score slightly for frequently accessed memories
            let access_boost = 1.0 + (entry.access_count as f64 * 0.01).min(0.2);
            let score = similarity * access_boost;
            ScoredMemory {
                entry: entry.clone(),
                score,
            }
        })
        .filter(|sm| sm.score > 0.0)
        .collect();

    scored.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    scored.truncate(limit);
    scored
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemoryCategory;
    use crate::indexer::extract_keywords;

    fn make_memory(id: &str, content: &str, category: MemoryCategory) -> MemoryEntry {
        MemoryEntry {
            id: id.to_string(),
            category,
            content: content.to_string(),
            keywords: extract_keywords(content),
            created_at: chrono::Utc::now(),
            access_count: 0,
        }
    }

    #[test]
    fn test_search_returns_relevant_results() {
        let memories = vec![
            make_memory("1", "Use rust and cargo for building the project", MemoryCategory::Decision),
            make_memory("2", "The database schema uses PostgreSQL with migrations", MemoryCategory::Pattern),
            make_memory("3", "User prefers dark mode in the terminal", MemoryCategory::Preference),
        ];

        let results = search_memories(&memories, "rust cargo build", 5);
        assert!(!results.is_empty());
        assert_eq!(results[0].entry.id, "1");
    }

    #[test]
    fn test_search_empty_query() {
        let memories = vec![
            make_memory("1", "some content here", MemoryCategory::Decision),
        ];

        let results = search_memories(&memories, "", 5);
        assert!(results.is_empty());
    }

    #[test]
    fn test_search_no_matches() {
        let memories = vec![
            make_memory("1", "rust cargo build system", MemoryCategory::Decision),
        ];

        let results = search_memories(&memories, "kubernetes docker containers", 5);
        assert!(results.is_empty());
    }

    #[test]
    fn test_search_respects_limit() {
        let memories = vec![
            make_memory("1", "rust cargo build system tools", MemoryCategory::Decision),
            make_memory("2", "rust cargo test framework", MemoryCategory::Pattern),
            make_memory("3", "rust cargo dependency management", MemoryCategory::Pattern),
        ];

        let results = search_memories(&memories, "rust cargo", 2);
        assert!(results.len() <= 2);
    }

    #[test]
    fn test_access_count_boosts_score() {
        let mut m1 = make_memory("1", "rust project setup", MemoryCategory::Decision);
        let m2 = make_memory("2", "rust project setup", MemoryCategory::Decision);
        m1.access_count = 10;

        let memories = vec![m1, m2];
        let results = search_memories(&memories, "rust project setup", 2);

        assert_eq!(results.len(), 2);
        // The frequently accessed memory should rank higher
        assert_eq!(results[0].entry.id, "1");
    }
}
