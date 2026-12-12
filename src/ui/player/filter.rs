//! The filter: the text field and the idiom chips, and what they apply to the lists.
//!
//! Typing edits a draft. Enter applies it (a query that does not parse keeps the field focused and
//! marked), Escape or leaving the field reverts the draft to what is applied. The idiom composes
//! with the applied text as one more `idiom:` clause.

use crate::model::Idiom;
use crate::query::{Clause, FieldKey, FieldValue, Predicate, Query, QueryError};

/// One change to the field, from a key or a paste.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FilterEdit {
    Insert(String),
    Backspace,
    Delete,
    Left,
    Right,
    Home,
    End,
    Apply,
    Revert,
}

/// What an edit did beyond changing the draft.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edited {
    /// The draft changed or the caret moved; nothing to reload.
    Typing,
    /// A new query is applied: the lists must reload.
    Applied,
    /// The field was left with what was already applied.
    Left,
    /// The draft does not parse; the field stays focused with an error.
    Rejected,
}

#[derive(Clone, Debug, Default)]
pub struct Filter {
    draft: String,
    /// The caret, in characters.
    cursor: usize,
    applied: String,
    editing: bool,
    error: Option<String>,
    idiom: Option<Idiom>,
}

impl Filter {
    /// A filter starting at `initial`. A query that does not parse is kept as an unapplied draft
    /// with its error, so the lists start unfiltered and the field says why.
    pub fn new(initial: &str) -> Self {
        let mut filter = Self {
            draft: initial.to_string(),
            cursor: initial.chars().count(),
            ..Self::default()
        };
        match Query::parse(initial) {
            Ok(_) => filter.applied = initial.to_string(),
            Err(e) => filter.error = Some(e.to_string()),
        }
        filter
    }

    pub fn is_editing(&self) -> bool {
        self.editing
    }

    pub fn draft(&self) -> &str {
        &self.draft
    }

    pub fn applied(&self) -> &str {
        &self.applied
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn idiom(&self) -> Option<Idiom> {
        self.idiom
    }

    /// Narrows to one idiom (or back to all). Whether that changed anything.
    pub fn set_idiom(&mut self, idiom: Option<Idiom>) -> bool {
        let changed = self.idiom != idiom;
        self.idiom = idiom;
        changed
    }

    /// Whether anything is applied (something Escape can back out of).
    pub fn is_applied(&self) -> bool {
        !self.applied.trim().is_empty() || self.idiom.is_some()
    }

    /// The caret in UTF-16 units, as the `input` node wants it.
    pub fn cursor_utf16(&self) -> usize {
        self.draft
            .chars()
            .take(self.cursor)
            .map(char::len_utf16)
            .sum()
    }

    /// The applied text and idiom as one query.
    pub fn query(&self) -> Result<Query, QueryError> {
        let mut query = Query::parse(&self.applied)?;
        if let Some(idiom) = self.idiom {
            query.clauses.push(Clause {
                negated: false,
                predicate: Predicate::Field {
                    key: FieldKey::Idiom,
                    value: FieldValue::Text {
                        value: idiom.as_str().to_string(),
                    },
                },
            });
        }
        Ok(query)
    }

    /// Puts the caret in the field, after the draft.
    pub fn focus(&mut self) {
        self.editing = true;
        self.cursor = self.draft.chars().count();
    }

    /// Leaves the field without applying: the draft goes back to what is applied.
    pub fn blur(&mut self) {
        self.draft.clone_from(&self.applied);
        self.cursor = self.draft.chars().count();
        self.editing = false;
        self.error = None;
    }

    /// Empties the field, the applied query and the idiom. Whether the lists must reload.
    pub fn clear(&mut self) -> bool {
        let changed = !self.applied.is_empty() || self.idiom.is_some();
        self.draft.clear();
        self.applied.clear();
        self.idiom = None;
        self.cursor = 0;
        self.editing = false;
        self.error = None;
        changed
    }

    pub fn edit(&mut self, edit: FilterEdit) -> Edited {
        match edit {
            FilterEdit::Insert(text) => {
                let text = text.replace(['\r', '\n'], "");
                if !text.is_empty() {
                    let at = self.byte_at(self.cursor);
                    self.draft.insert_str(at, &text);
                    self.cursor += text.chars().count();
                    self.error = None;
                }
            }
            FilterEdit::Backspace => {
                if self.cursor > 0 {
                    let at = self.byte_at(self.cursor - 1);
                    self.draft.remove(at);
                    self.cursor -= 1;
                    self.error = None;
                }
            }
            FilterEdit::Delete => {
                if self.cursor < self.draft.chars().count() {
                    let at = self.byte_at(self.cursor);
                    self.draft.remove(at);
                    self.error = None;
                }
            }
            FilterEdit::Left => self.cursor = self.cursor.saturating_sub(1),
            FilterEdit::Right => {
                self.cursor = (self.cursor + 1).min(self.draft.chars().count());
            }
            FilterEdit::Home => self.cursor = 0,
            FilterEdit::End => self.cursor = self.draft.chars().count(),
            FilterEdit::Revert => {
                self.blur();
                return Edited::Left;
            }
            FilterEdit::Apply => return self.apply(),
        }
        Edited::Typing
    }

    fn apply(&mut self) -> Edited {
        if self.draft == self.applied {
            self.blur();
            return Edited::Left;
        }
        match Query::parse(&self.draft) {
            Ok(_) => {
                self.applied.clone_from(&self.draft);
                self.editing = false;
                self.error = None;
                Edited::Applied
            }
            Err(e) => {
                self.error = Some(e.to_string());
                Edited::Rejected
            }
        }
    }

    fn byte_at(&self, chars: usize) -> usize {
        self.draft
            .char_indices()
            .nth(chars)
            .map_or(self.draft.len(), |(i, _)| i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn type_in(f: &mut Filter, s: &str) {
        f.edit(FilterEdit::Insert(s.to_string()));
    }

    #[test]
    fn enter_applies_and_escape_reverts_to_the_applied_query() {
        let mut f = Filter::new("bach");
        f.focus();
        type_in(&mut f, " year:1980s");
        assert_eq!(f.draft(), "bach year:1980s");
        assert_eq!(f.applied(), "bach");

        assert_eq!(f.edit(FilterEdit::Revert), Edited::Left);
        assert_eq!(
            (f.draft(), f.applied(), f.is_editing()),
            ("bach", "bach", false)
        );

        f.focus();
        type_in(&mut f, " year:1980s");
        assert_eq!(f.edit(FilterEdit::Apply), Edited::Applied);
        assert_eq!((f.applied(), f.is_editing()), ("bach year:1980s", false));

        f.focus();
        assert_eq!(f.edit(FilterEdit::Apply), Edited::Left);
    }

    #[test]
    fn a_query_that_does_not_parse_keeps_the_field_focused_with_an_error() {
        let mut f = Filter::new("");
        f.focus();
        type_in(&mut f, "year:soon");
        assert_eq!(f.edit(FilterEdit::Apply), Edited::Rejected);
        assert!(f.is_editing());
        assert!(f.error().is_some());
        assert_eq!(f.applied(), "");

        f.edit(FilterEdit::Backspace);
        assert!(f.error().is_none(), "editing again clears the mark");

        let bad = Filter::new("composer:\"bach");
        assert!(bad.error().is_some());
        assert_eq!(bad.applied(), "");
    }

    #[test]
    fn the_idiom_composes_with_the_applied_text() {
        use crate::query::{FieldKey, Predicate};
        let mut f = Filter::new("bach");
        assert_eq!(f.query().unwrap().clauses.len(), 1);
        assert!(f.set_idiom(Some(Idiom::Score)));
        assert!(!f.set_idiom(Some(Idiom::Score)));
        let query = f.query().unwrap();
        assert!(matches!(
            &query.clauses[1].predicate,
            Predicate::Field {
                key: FieldKey::Idiom,
                ..
            }
        ));
        assert!(f.is_applied());

        assert!(f.clear());
        assert_eq!((f.idiom(), f.applied()), (None, ""));
        assert!(!f.is_applied());
    }

    #[test]
    fn the_caret_edits_in_place_across_multibyte_text() {
        let mut f = Filter::new("坂本龍一");
        f.focus();
        f.edit(FilterEdit::Left);
        f.edit(FilterEdit::Left);
        type_in(&mut f, "·");
        assert_eq!(f.draft(), "坂本·龍一");
        assert_eq!(f.cursor_utf16(), 3);
        f.edit(FilterEdit::Delete);
        f.edit(FilterEdit::Home);
        f.edit(FilterEdit::Backspace);
        assert_eq!(f.draft(), "坂本·一");
        f.edit(FilterEdit::End);
        f.edit(FilterEdit::Backspace);
        assert_eq!(f.draft(), "坂本·");
    }
}
