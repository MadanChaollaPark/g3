use std::collections::HashMap;

/// Stop words to filter out during keyword extraction
const STOP_WORDS: &[&str] = &[
    "a", "an", "the", "is", "are", "was", "were", "be", "been", "being", "have", "has", "had",
    "do", "does", "did", "will", "would", "could", "should", "may", "might", "shall", "can",
    "need", "dare", "ought", "used", "to", "of", "in", "for", "on", "with", "at", "by", "from",
    "as", "into", "through", "during", "before", "after", "above", "below", "between", "out",
    "off", "over", "under", "again", "further", "then", "once", "here", "there", "when", "where",
    "why", "how", "all", "both", "each", "few", "more", "most", "other", "some", "such", "no",
    "nor", "not", "only", "own", "same", "so", "than", "too", "very", "just", "because", "but",
    "and", "or", "if", "while", "about", "up", "that", "this", "it", "its", "i", "we", "you",
    "they", "he", "she", "me", "him", "her", "us", "them", "my", "our", "your", "their", "what",
    "which", "who", "whom", "these", "those", "am", "also", "don", "t", "s", "re", "ve", "ll",
    "d", "m", "didn", "doesn", "isn", "wasn", "weren", "hasn", "haven", "hadn", "won", "wouldn",
    "couldn", "shouldn", "mustn",
];

/// Extract keywords with TF-IDF-style weights from text.
/// Returns a vector of (keyword, weight) pairs sorted by weight descending.
pub fn extract_keywords(text: &str) -> Vec<(String, f64)> {
    let tokens = tokenize(text);
    if tokens.is_empty() {
        return Vec::new();
    }

    // Count term frequencies
    let mut term_freq: HashMap<String, usize> = HashMap::new();
    let total_tokens = tokens.len() as f64;

    for token in &tokens {
        *term_freq.entry(token.clone()).or_insert(0) += 1;
    }

    // Compute TF weights with length bonus for longer/rarer terms
    let mut keywords: Vec<(String, f64)> = term_freq
        .into_iter()
        .map(|(term, count)| {
            let tf = count as f64 / total_tokens;
            // Boost longer terms (more specific)
            let length_bonus = if term.len() > 8 {
                1.5
            } else if term.len() > 5 {
                1.2
            } else {
                1.0
            };
            let weight = tf * length_bonus;
            (term, weight)
        })
        .collect();

    // Sort by weight descending
    keywords.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

    // Keep top 30 keywords
    keywords.truncate(30);

    // Normalize weights to [0, 1]
    if let Some(max_weight) = keywords.first().map(|(_, w)| *w) {
        if max_weight > 0.0 {
            for (_, weight) in &mut keywords {
                *weight /= max_weight;
            }
        }
    }

    keywords
}

/// Compute cosine similarity between two keyword vectors.
pub fn cosine_similarity(a: &[(String, f64)], b: &[(String, f64)]) -> f64 {
    let a_map: HashMap<&str, f64> = a.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    let b_map: HashMap<&str, f64> = b.iter().map(|(k, v)| (k.as_str(), *v)).collect();

    let mut dot_product = 0.0;
    let mut norm_a = 0.0;
    let mut norm_b = 0.0;

    // Compute dot product over shared keys
    for (key, a_val) in &a_map {
        norm_a += a_val * a_val;
        if let Some(b_val) = b_map.get(key) {
            dot_product += a_val * b_val;
        }
    }

    for (_, b_val) in &b_map {
        norm_b += b_val * b_val;
    }

    let denominator = norm_a.sqrt() * norm_b.sqrt();
    if denominator == 0.0 {
        0.0
    } else {
        dot_product / denominator
    }
}

/// Tokenize text into lowercase words, filtering stop words and short tokens.
fn tokenize(text: &str) -> Vec<String> {
    let stop_set: std::collections::HashSet<&str> = STOP_WORDS.iter().copied().collect();

    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .filter(|word| {
            let word = word.trim();
            word.len() >= 2 && !stop_set.contains(word)
        })
        .map(|w| w.trim().to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_keywords_basic() {
        let keywords = extract_keywords("The user prefers rust and cargo for building projects");
        assert!(!keywords.is_empty());
        // "rust", "cargo", "building", "projects", "prefers" should be present
        let terms: Vec<&str> = keywords.iter().map(|(k, _)| k.as_str()).collect();
        assert!(terms.contains(&"rust"));
        assert!(terms.contains(&"cargo"));
    }

    #[test]
    fn test_extract_keywords_empty() {
        let keywords = extract_keywords("");
        assert!(keywords.is_empty());
    }

    #[test]
    fn test_extract_keywords_stop_words_only() {
        let keywords = extract_keywords("the a an is are was");
        assert!(keywords.is_empty());
    }

    #[test]
    fn test_cosine_similarity_identical() {
        let a = vec![("rust".to_string(), 1.0), ("cargo".to_string(), 0.5)];
        let b = vec![("rust".to_string(), 1.0), ("cargo".to_string(), 0.5)];
        let sim = cosine_similarity(&a, &b);
        assert!((sim - 1.0).abs() < 0.001);
    }

    #[test]
    fn test_cosine_similarity_orthogonal() {
        let a = vec![("rust".to_string(), 1.0)];
        let b = vec![("python".to_string(), 1.0)];
        let sim = cosine_similarity(&a, &b);
        assert!((sim - 0.0).abs() < 0.001);
    }

    #[test]
    fn test_cosine_similarity_partial() {
        let a = vec![("rust".to_string(), 1.0), ("cargo".to_string(), 0.5)];
        let b = vec![("rust".to_string(), 0.8), ("python".to_string(), 0.6)];
        let sim = cosine_similarity(&a, &b);
        assert!(sim > 0.0 && sim < 1.0);
    }

    #[test]
    fn test_cosine_similarity_empty() {
        let a: Vec<(String, f64)> = vec![];
        let b = vec![("rust".to_string(), 1.0)];
        let sim = cosine_similarity(&a, &b);
        assert!((sim - 0.0).abs() < 0.001);
    }

    #[test]
    fn test_keywords_are_normalized() {
        let keywords = extract_keywords("rust rust rust cargo cargo python");
        if let Some((_, weight)) = keywords.first() {
            assert!((*weight - 1.0).abs() < 0.001, "max weight should be 1.0");
        }
    }
}
