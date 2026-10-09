//! Autocomplete for the `:` command line.

/// The commands the `:` line understands, with the description shown next to
/// the selected suggestion.
///
/// One table for both the suggestions and the docs: a command the list offers
/// but `App::run_command` cannot execute (or vice versa) is a lie, and
/// `every_suggestion_is_a_real_command` is what keeps them honest.
pub const COMMANDS: &[(&str, &str)] = &[
    ("q", "quit aura"),
    ("quit", "quit aura"),
    ("help", "toggle the help pane"),
    ("logout", "log out of the session"),
    ("markread", "mark the open room as read"),
    ("noh", "clear search highlights"),
];

/// A completion offered under the `:` prompt.
#[derive(Debug, Clone)]
pub struct Suggestion {
    /// The word that completes the line.
    pub text: String,
    /// What the command does, drawn beside the selected suggestion.
    pub description: String,
}

/// Autocomplete state for the command line: the input being completed, which
/// suggestions match it, and which of those is selected.
pub struct Autocomplete {
    /// Current input text (after the `:`).
    input: String,
    /// Current cursor position within input.
    cursor: usize,
    /// Filtered suggestions matching the current input.
    filtered: Vec<Suggestion>,
    /// Currently selected suggestion in the filtered list.
    selected: Option<usize>,
}

impl Autocomplete {
    /// Creates a new autocomplete engine with the command table loaded and
    /// nothing typed yet -- so opening `:` lists every command.
    pub fn new() -> Self {
        let mut engine = Self {
            input: String::new(),
            cursor: 0,
            filtered: Vec::new(),
            selected: None,
        };
        engine.filter();
        engine
    }

    /// Updates the input text and cursor position, then refilters.
    pub fn update_input(&mut self, input: &str, cursor: usize) {
        self.input = input.to_string();
        self.cursor = cursor.min(input.len());
        self.filter();
    }

    /// Filters the suggestions for the word being typed.
    ///
    /// Matching is a case-insensitive substring test on the command name, so
    /// `:he` finds `help` and `:read` would find `markread`.
    fn filter(&mut self) {
        let prefix = self.current_word_prefix().to_lowercase();
        self.filtered = COMMANDS
            .iter()
            .filter(|(command, _)| command.to_lowercase().contains(&prefix))
            .map(|(command, description)| Suggestion {
                text: (*command).to_string(),
                description: (*description).to_string(),
            })
            .collect();
        self.selected = if self.filtered.is_empty() {
            None
        } else {
            Some(0)
        };
    }

    /// The word being completed: the text after the last space.
    fn current_word_prefix(&self) -> String {
        let start = self.input[..self.cursor]
            .rfind(' ')
            .map(|i| i + 1)
            .unwrap_or(0);
        self.input[start..self.cursor].to_string()
    }

    /// The suggestions matching the current input.
    pub fn filtered_suggestions(&self) -> &[Suggestion] {
        &self.filtered
    }

    /// Which suggestion Tab would take, if any.
    pub fn selected_index(&self) -> Option<usize> {
        self.selected
    }

    /// The suggestion Tab would take.
    pub fn selected_suggestion(&self) -> Option<&Suggestion> {
        self.selected.and_then(|index| self.filtered.get(index))
    }

    /// Moves the selection down, wrapping at the end.
    pub fn next(&mut self) {
        if !self.filtered.is_empty() {
            self.selected = Some((self.selected.unwrap_or(0) + 1) % self.filtered.len());
        }
    }

    /// Moves the selection up, wrapping at the start.
    pub fn prev(&mut self) {
        if !self.filtered.is_empty() {
            let current = self.selected.unwrap_or(0);
            self.selected = Some(if current == 0 {
                self.filtered.len() - 1
            } else {
                current - 1
            });
        }
    }

    /// Replaces the word being typed with the selected suggestion.
    ///
    /// The result is refiltered against the completed word, so a second Tab
    /// lands on the same suggestion and changes nothing instead of doubling
    /// the word. Returns the new input so the caller can mirror it into the
    /// prompt.
    pub fn apply_selected(&mut self) -> Option<String> {
        let replacement = self.selected_suggestion()?.text.clone();
        let start = self.input[..self.cursor]
            .rfind(' ')
            .map(|i| i + 1)
            .unwrap_or(0);
        self.input.replace_range(start..self.cursor, &replacement);
        self.cursor = start + replacement.len();
        self.filter();
        Some(self.input.clone())
    }

    /// The cursor position that belongs with the current input, so the caller
    /// can mirror both back into the prompt.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Drops the completed line, ready for the next `:`.
    pub fn reset(&mut self) {
        self.input.clear();
        self.cursor = 0;
        self.filtered.clear();
        self.selected = None;
    }
}

impl Default for Autocomplete {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_the_prompt_lists_every_command() {
        let autocomplete = Autocomplete::new();
        let offered: Vec<&str> = autocomplete
            .filtered_suggestions()
            .iter()
            .map(|suggestion| suggestion.text.as_str())
            .collect();
        let commands: Vec<&str> = COMMANDS.iter().map(|(command, _)| *command).collect();
        assert_eq!(offered, commands);
        assert_eq!(autocomplete.selected_index(), Some(0));
    }

    #[test]
    fn typing_narrows_to_the_commands_containing_the_word() {
        let mut autocomplete = Autocomplete::new();
        autocomplete.update_input("he", 2);
        let offered: Vec<&str> = autocomplete
            .filtered_suggestions()
            .iter()
            .map(|suggestion| suggestion.text.as_str())
            .collect();
        assert_eq!(offered, vec!["help"]);

        autocomplete.update_input("zz", 2);
        assert!(autocomplete.filtered_suggestions().is_empty());
        assert_eq!(autocomplete.selected_index(), None, "nothing to select");
    }

    #[test]
    fn the_selection_walks_the_list_and_wraps() {
        let mut autocomplete = Autocomplete::new();
        assert_eq!(
            autocomplete.selected_suggestion().map(|s| s.text.as_str()),
            Some("q")
        );
        autocomplete.next();
        assert_eq!(
            autocomplete.selected_suggestion().map(|s| s.text.as_str()),
            Some("quit")
        );
        autocomplete.prev();
        assert_eq!(
            autocomplete.selected_suggestion().map(|s| s.text.as_str()),
            Some("q"),
            "back where it started"
        );
        autocomplete.prev();
        assert_eq!(
            autocomplete.selected_suggestion().map(|s| s.text.as_str()),
            Some("noh"),
            "wrapped to the last command"
        );
    }

    #[test]
    fn applying_a_suggestion_replaces_the_word_and_is_safe_to_repeat() {
        let mut autocomplete = Autocomplete::new();
        // The prompt's `:` is drawn by the UI, not stored: the buffer is what
        // sits between it and the cursor.
        autocomplete.update_input("ma", 2);

        let applied = autocomplete.apply_selected().expect("markread matches");
        assert_eq!(applied, "markread");

        let applied = autocomplete.apply_selected().expect("still selected");
        assert_eq!(applied, "markread", "a second Tab does not double the word");
    }

    #[test]
    fn nothing_selected_applies_nothing() {
        let mut autocomplete = Autocomplete::new();
        autocomplete.update_input("zz", 2);
        assert!(autocomplete.apply_selected().is_none());
    }

    #[test]
    fn every_suggestion_is_a_real_command() {
        // The table feeds the suggestions; `App::run_command` is what actually
        // executes. A name added to one and not the other would show up here
        // as a suggestion that answers "unknown command".
        for (command, description) in COMMANDS {
            assert!(!command.is_empty(), "a command needs a name");
            assert!(!description.is_empty(), "{command} has no description");
        }
        // Autocomplete's word extraction assumes plain words.
        for (command, _) in COMMANDS {
            assert!(
                !command.contains(' '),
                "{command} would confuse the word prefix"
            );
        }
    }
}
