//! The autocomplete list under the search box (DESIGN §6, prefix search): its
//! state and keyboard handling, kept free of the DOM so it is tested natively.
//! The page renders it with the ARIA combobox pattern: the input is the
//! combobox, the list a listbox, and the active option is named by
//! `aria-activedescendant` (focus stays in the input).

/// Wait this long after the last keystroke before fetching completions.
pub const DEBOUNCE_MS: i32 = 200;

/// Id of the listbox, for `aria-controls`.
pub const LISTBOX_ID: &str = "suggestions";

/// Id of option `i`, for `aria-activedescendant`.
pub fn option_id(i: usize) -> String {
    format!("suggestion-{i}")
}

/// A key the list reacts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nav {
    Down,
    Up,
    Enter,
    Escape,
}

/// What the page does after [`Suggestions::key`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyOutcome {
    /// Not ours: let the browser handle the key (Enter submits the form).
    Ignored,
    /// Handled: prevent the browser's default.
    Handled,
    /// Put this completion in place of the unfinished word and search.
    Choose(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Suggestions {
    /// The unfinished word the items complete (normalized, see
    /// `clover_index::query_prefix`).
    pub prefix: String,
    /// Index terms starting with `prefix`, most frequent first.
    pub items: Vec<String>,
    /// The highlighted option.
    pub active: Option<usize>,
    open: bool,
}

impl Suggestions {
    /// Completions for `prefix` arrived: show them, nothing highlighted.
    pub fn show(prefix: String, items: Vec<String>) -> Self {
        Self {
            open: !items.is_empty(),
            prefix,
            items,
            active: None,
        }
    }

    /// The list is visible (`aria-expanded`).
    pub fn is_open(&self) -> bool {
        self.open && !self.items.is_empty()
    }

    pub fn close(&mut self) {
        self.open = false;
        self.active = None;
    }

    /// `aria-activedescendant` of the input.
    pub fn active_id(&self) -> Option<String> {
        self.active.filter(|_| self.is_open()).map(option_id)
    }

    /// Handle a key pressed in the input. ↓/↑ open the list and move through
    /// it, wrapping; Enter chooses the highlighted option (with none
    /// highlighted it submits the typed words); Escape closes the list.
    pub fn key(&mut self, nav: Nav) -> KeyOutcome {
        let n = self.items.len();
        if n == 0 {
            return KeyOutcome::Ignored;
        }
        match nav {
            Nav::Down | Nav::Up if !self.open => {
                self.open = true;
                self.active = Some(if nav == Nav::Down { 0 } else { n - 1 });
                KeyOutcome::Handled
            }
            Nav::Down => {
                self.active = Some(self.active.map_or(0, |i| (i + 1) % n));
                KeyOutcome::Handled
            }
            Nav::Up => {
                self.active = Some(self.active.map_or(n - 1, |i| (i + n - 1) % n));
                KeyOutcome::Handled
            }
            Nav::Enter => match self.active.filter(|_| self.open) {
                Some(i) => {
                    let choice = self.items[i].clone();
                    self.close();
                    KeyOutcome::Choose(choice)
                }
                None => {
                    self.close();
                    KeyOutcome::Ignored
                }
            },
            Nav::Escape if self.open => {
                self.close();
                KeyOutcome::Handled
            }
            Nav::Escape => KeyOutcome::Ignored,
        }
    }
}

/// `draft` with its unfinished last word replaced by `completion`, and a
/// space after it: the chosen word is finished, so it is not expanded again.
pub fn complete_last_word(draft: &str, completion: &str) -> String {
    let head = draft.trim_end_matches(char::is_alphanumeric);
    format!("{head}{completion} ")
}

/// The types to suggest after `type:` (or `-type:`): those of `known` that
/// start with `typed`, the value typed so far, in `known`'s order.
pub fn type_suggestions(known: &[String], typed: &str) -> Vec<String> {
    known
        .iter()
        .filter(|t| t.starts_with(typed))
        .cloned()
        .collect()
}

/// `draft` with a chosen suggestion put in: a type completes the unfinished
/// `type:` filter, a word the unfinished last word. Either way a space
/// follows.
pub fn apply_choice(draft: &str, choice: &str) -> String {
    if clover_index::type_prefix(draft).is_some() {
        clover_index::complete_type(draft, choice)
    } else {
        complete_last_word(draft, choice)
    }
}

/// The option's text split into the typed prefix and the rest, for emphasis.
/// The whole text is the rest if it doesn't start with the prefix.
pub fn split_completion<'a>(prefix: &str, item: &'a str) -> (&'a str, &'a str) {
    match item.strip_prefix(prefix) {
        Some(rest) => (&item[..prefix.len()], rest),
        None => ("", item),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list() -> Suggestions {
        Suggestions::show(
            "fr".into(),
            vec!["free".into(), "freenet".into(), "from".into()],
        )
    }

    #[test]
    fn shows_and_closes() {
        let s = list();
        assert!(s.is_open());
        assert_eq!(s.active, None);
        assert_eq!(s.active_id(), None);
        assert!(!Suggestions::show("zz".into(), vec![]).is_open());
        assert!(!Suggestions::default().is_open());
        let mut s = list();
        s.close();
        assert!(!s.is_open());
    }

    #[test]
    fn arrows_move_and_wrap() {
        let mut s = list();
        assert_eq!(s.key(Nav::Down), KeyOutcome::Handled);
        assert_eq!(s.active, Some(0));
        assert_eq!(s.active_id().as_deref(), Some("suggestion-0"));
        s.key(Nav::Down);
        s.key(Nav::Down);
        assert_eq!(s.active, Some(2));
        s.key(Nav::Down);
        assert_eq!(s.active, Some(0), "wraps to the top");
        s.key(Nav::Up);
        assert_eq!(s.active, Some(2), "wraps to the bottom");

        let mut s = list();
        s.key(Nav::Up);
        assert_eq!(
            s.active,
            Some(2),
            "↑ with nothing active starts at the bottom"
        );
    }

    #[test]
    fn arrows_reopen_a_closed_list() {
        let mut s = list();
        s.key(Nav::Escape);
        assert!(!s.is_open());
        assert_eq!(s.key(Nav::Down), KeyOutcome::Handled);
        assert!(s.is_open());
        assert_eq!(s.active, Some(0));
        s.close();
        s.key(Nav::Up);
        assert_eq!(s.active, Some(2));
    }

    #[test]
    fn enter_chooses_the_active_option() {
        let mut s = list();
        s.key(Nav::Down);
        s.key(Nav::Down);
        assert_eq!(s.key(Nav::Enter), KeyOutcome::Choose("freenet".into()));
        assert!(!s.is_open());

        // Nothing highlighted: Enter submits the form as typed.
        let mut s = list();
        assert_eq!(s.key(Nav::Enter), KeyOutcome::Ignored);
        assert!(!s.is_open());
        // A closed list with a stale highlight doesn't choose.
        let mut s = list();
        s.key(Nav::Down);
        s.open = false;
        assert_eq!(s.key(Nav::Enter), KeyOutcome::Ignored);
    }

    #[test]
    fn escape_closes_once() {
        let mut s = list();
        s.key(Nav::Down);
        assert_eq!(s.key(Nav::Escape), KeyOutcome::Handled);
        assert!(!s.is_open());
        assert_eq!(s.active_id(), None);
        assert_eq!(
            s.key(Nav::Escape),
            KeyOutcome::Ignored,
            "the browser's own Escape"
        );
    }

    #[test]
    fn no_items_ignores_everything() {
        let mut s = Suggestions::default();
        for nav in [Nav::Down, Nav::Up, Nav::Enter, Nav::Escape] {
            assert_eq!(s.key(nav), KeyOutcome::Ignored);
        }
    }

    #[test]
    fn replaces_the_last_word() {
        assert_eq!(
            complete_last_word("freenet sea", "search"),
            "freenet search "
        );
        assert_eq!(complete_last_word("Fre", "freenet"), "freenet ");
        assert_eq!(complete_last_word("a-gr", "größe"), "a-größe ");
        assert_eq!(complete_last_word("", "x"), "x ");
    }

    #[test]
    fn type_completion() {
        let known: Vec<String> = [
            "page", "peep", "profile", "room", "app", "website", "freebird", "freefold",
        ]
        .iter()
        .map(|t| t.to_string())
        .collect();
        assert_eq!(type_suggestions(&known, "p"), ["page", "peep", "profile"]);
        assert_eq!(type_suggestions(&known, "free"), ["freebird", "freefold"]);
        assert_eq!(type_suggestions(&known, "").len(), known.len());
        assert!(type_suggestions(&known, "x").is_empty());
        assert_eq!(
            apply_choice("freenet type:pe", "peep"),
            "freenet type:peep "
        );
        assert_eq!(
            apply_choice("freenet -type:", "room"),
            "freenet -type:room "
        );
        assert_eq!(
            apply_choice("type:peep fre", "freenet"),
            "type:peep freenet "
        );
    }

    #[test]
    fn splits_for_emphasis() {
        assert_eq!(split_completion("fr", "freenet"), ("fr", "eenet"));
        assert_eq!(split_completion("grö", "größe"), ("grö", "ße"));
        assert_eq!(split_completion("x", "freenet"), ("", "freenet"));
        assert_eq!(option_id(3), "suggestion-3");
    }
}
