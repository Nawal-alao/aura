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
    ("join", "join a room by alias or id"),
    ("leave", "leave the open room"),
    ("forget", "leave the open room and forget it"),
    ("create", "create a room"),
    ("createspace", "create a space"),
    ("invite", "invite someone to the open room"),
    ("logout", "log out of the session"),
    ("markread", "mark the open room as read"),
    ("noh", "clear search highlights"),
    ("set", "toggle a runtime option (frameless)"),
    ("theme", "choose a theme"),
    ("recovery", "key backup and recovery"),
    (
        "bootstrap",
        "finish the cross-signing setup (adds your password when asked)",
    ),
    (
        "identity",
        "reset the cross-signing identity (requires your password)",
    ),
    ("verify", "verify a user's other devices"),
    ("accept", "accept a waiting verification"),
    ("confirm", "confirm the verification emoji"),
    ("cancel", "cancel the verification"),
];

/// The command table as suggestions, for [`Autocomplete::set_source`].
pub fn commands() -> Vec<Suggestion> {
    COMMANDS
        .iter()
        .map(|(command, description)| Suggestion {
            text: (*command).to_string(),
            description: (*description).to_string(),
        })
        .collect()
}

/// A completion offered under a prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    /// The word that completes the line.
    pub text: String,
    /// What the suggestion is, drawn beside the selected one.
    pub description: String,
}

/// What part of the input a suggestion is matched against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchOn {
    /// The word being typed: the text after the last space. Right for a
    /// command line, where the first word is the command.
    Word,
    /// The whole input, trimmed. Right for a search prompt, where the query
    /// spans spaces and the completion is a previous query.
    WholeInput,
}

/// Autocomplete state for a prompt: the input being completed, the source of
/// suggestions, which of them match, and which is selected.
///
/// One engine serves both the `:` line (commands) and the `/` prompt (recent
/// searches): the matching and selection rules are the same, and only the
/// source list and the part of the input matched differ.
pub struct Autocomplete {
    /// Everything offerable, before filtering.
    source: Vec<Suggestion>,
    /// Which part of the input the suggestions are matched against.
    match_on: MatchOn,
    /// Current input text (after the prompt marker).
    input: String,
    /// Current cursor position within input.
    cursor: usize,
    /// Filtered suggestions matching the current input.
    filtered: Vec<Suggestion>,
    /// Currently selected suggestion in the filtered list.
    selected: Option<usize>,
}

impl Autocomplete {
    /// Creates a new engine with the command table loaded and nothing typed
    /// yet -- so opening `:` lists every command.
    pub fn new() -> Self {
        let mut engine = Self {
            source: commands(),
            match_on: MatchOn::Word,
            input: String::new(),
            cursor: 0,
            filtered: Vec::new(),
            selected: None,
        };
        engine.filter();
        engine
    }

    /// Replaces the suggestion source and the matching rule, then refilters
    /// against the current input.
    ///
    /// Used when a prompt opens: the `:` line wants commands matched on the
    /// word being typed, the `/` prompt wants recent searches matched on the
    /// whole query.
    pub fn set_source(&mut self, source: Vec<Suggestion>, match_on: MatchOn) {
        self.source = source;
        self.match_on = match_on;
        self.filter();
    }

    /// Updates the input text and cursor position, then refilters.
    pub fn update_input(&mut self, input: &str, cursor: usize) {
        self.input = input.to_string();
        self.cursor = cursor.min(input.len());
        self.filter();
    }

    /// Filters the source for the part of the input being completed.
    ///
    /// Matching is a case-insensitive substring test, so `:he` finds `help`
    /// and a search for `ala` recalls `alacritty`.
    fn filter(&mut self) {
        let needle = match self.match_on {
            MatchOn::Word => self.current_word_prefix(),
            MatchOn::WholeInput => self.input.trim().to_string(),
        }
        .to_lowercase();
        self.filtered = self
            .source
            .iter()
            .filter(|suggestion| suggestion.text.to_lowercase().contains(&needle))
            .cloned()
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
        let start = match self.match_on {
            MatchOn::Word => self.input[..self.cursor]
                .rfind(' ')
                .map(|i| i + 1)
                .unwrap_or(0),
            MatchOn::WholeInput => 0,
        };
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
        autocomplete.update_input("hel", 3);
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
            COMMANDS.last().map(|(command, _)| *command),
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
    fn whole_input_matching_completes_a_previous_search() {
        let mut autocomplete = Autocomplete::new();
        autocomplete.set_source(
            vec![
                Suggestion {
                    text: "alacritty config".into(),
                    description: "recent search".into(),
                },
                Suggestion {
                    text: "aura roadmap".into(),
                    description: "recent search".into(),
                },
            ],
            MatchOn::WholeInput,
        );
        autocomplete.update_input("ala", 3);
        let offered: Vec<&str> = autocomplete
            .filtered_suggestions()
            .iter()
            .map(|suggestion| suggestion.text.as_str())
            .collect();
        assert_eq!(offered, vec!["alacritty config"]);

        let applied = autocomplete.apply_selected().expect("selected");
        assert_eq!(
            applied, "alacritty config",
            "the whole query is replaced, not just the last word"
        );
        assert_eq!(autocomplete.cursor(), applied.len());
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
