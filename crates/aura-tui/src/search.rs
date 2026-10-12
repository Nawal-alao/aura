//! Fuzzy search for messages in the timeline.

use fuzzy_matcher::FuzzyMatcher;
use fuzzy_matcher::skim::SkimMatcherV2;

/// A fuzzy search result for a message.
#[derive(Debug, Clone)]
pub struct SearchMatch {
    /// Index of the message in the timeline.
    pub message_index: usize,
    /// The matched score (higher is better).
    pub score: i64,
}

/// Fuzzy search engine for the timeline.
pub struct TimelineSearch {
    matcher: SkimMatcherV2,
    query: String,
    results: Vec<SearchMatch>,
}

impl TimelineSearch {
    /// Creates a new fuzzy search engine.
    pub fn new() -> Self {
        Self {
            matcher: SkimMatcherV2::default(),
            query: String::new(),
            results: Vec::new(),
        }
    }

    /// Updates the search query and re-searches the timeline.
    ///
    /// Matching is fuzzy -- `hlo` finds `hello` -- and results arrive ordered
    /// by score, best first, which is also the order a jump prefers.
    pub fn search<'a>(
        &mut self,
        query: &str,
        messages: impl IntoIterator<Item = &'a crate::ui::Message>,
    ) {
        self.query = query.to_string();
        self.results.clear();

        if query.is_empty() {
            return;
        }

        for (index, message) in messages.into_iter().enumerate() {
            if let Some(score) = self.matcher.fuzzy_match(&message.body, query)
                && score > 0
            {
                self.results.push(SearchMatch {
                    message_index: index,
                    score,
                });
            }
        }

        // Sort by score (highest first)
        self.results
            .sort_by_key(|found| std::cmp::Reverse(found.score));
    }

    /// Gets the current search query.
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Gets the current search results.
    pub fn results(&self) -> &[SearchMatch] {
        &self.results
    }

    /// Clears the search.
    pub fn clear(&mut self) {
        self.query.clear();
        self.results.clear();
    }
}

impl Default for TimelineSearch {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(event_id: &str, body: &str) -> crate::ui::Message {
        crate::ui::Message {
            event_id: event_id.into(),
            sender: "@a:matrix.org".into(),
            body: body.into(),
            timestamp: 1,
            decrypted: true,
            is_own: false,
            thread_root: None,
            mxc_uri: None,
            file_name: None,
            reply: None,
            reactions: vec![],
        }
    }

    #[test]
    fn test_fuzzy_search() {
        let mut search = TimelineSearch::new();
        let messages = vec![
            message("$1", "hello world"),
            message("$2", "hello there"),
            message("$3", "goodbye world"),
        ];

        search.search("hello", &messages);
        assert_eq!(search.results().len(), 2);

        search.search("world", &messages);
        assert_eq!(search.results().len(), 2);

        search.search("xyz", &messages);
        assert_eq!(search.results().len(), 0);
    }

    #[test]
    fn results_carry_the_index_of_the_message_they_matched() {
        let mut search = TimelineSearch::new();
        let messages = vec![
            message("$1", "salut"),
            message("$2", "à plus tard"),
            message("$3", "salut toi"),
        ];

        search.search("salut", &messages);
        let mut indices: Vec<usize> = search
            .results()
            .iter()
            .map(|found| found.message_index)
            .collect();
        indices.sort_unstable();
        assert_eq!(indices, vec![0, 2]);
    }

    #[test]
    fn an_accented_body_still_matches() {
        let mut search = TimelineSearch::new();
        let messages = vec![message("$1", "salut, ça va ?")];

        search.search("ça", &messages);
        assert_eq!(search.results().len(), 1);

        search.search("zzz", &messages);
        assert_eq!(search.results().len(), 0);
    }

    #[test]
    fn an_empty_query_clears_the_results() {
        let mut search = TimelineSearch::new();
        let messages = vec![message("$1", "salut")];

        search.search("salut", &messages);
        assert_eq!(search.results().len(), 1);

        search.search("", &messages);
        assert_eq!(search.query(), "");
        assert!(search.results().is_empty());

        search.search("salut", &messages);
        search.clear();
        assert_eq!(search.query(), "");
        assert!(search.results().is_empty());
    }
}
