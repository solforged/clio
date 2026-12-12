//! Keys to messages. Pure: the same key in the same state always means the same thing.
//!
//! Shifted letters arrive as the lowercase letter with `shift` set (`N` is `n` + shift), so they
//! are matched that way. Symbols are matched by name whatever Shift says, because a terminal may or
//! may not report it for `+` or `?`.

use super::filter::FilterEdit;
use super::{Act, Nav, PlayerApp, PlayerMsg, PlayerTab, Seek, Volume};
use tern_sdk::Key;

const SEEK_MS: i64 = 10_000;
const VOLUME_STEP: f64 = 0.05;

/// A key typed into the focused filter field.
pub fn filter_key(key: &Key) -> Option<PlayerMsg> {
    if key.is("ctrl+c") {
        return Some(PlayerMsg::Quit);
    }
    if key.ctrl || key.alt || key.meta {
        return None;
    }
    let edit = match key.name.as_str() {
        "escape" => FilterEdit::Revert,
        "enter" => FilterEdit::Apply,
        "backspace" => FilterEdit::Backspace,
        "delete" => FilterEdit::Delete,
        "left" => FilterEdit::Left,
        "right" => FilterEdit::Right,
        "home" => FilterEdit::Home,
        "end" => FilterEdit::End,
        "paste" => FilterEdit::Insert(key.text.clone()?),
        _ => FilterEdit::Insert(key.typed()?.to_owned()),
    };
    Some(PlayerMsg::Filter(edit))
}

/// A key pressed anywhere else.
pub fn map_key(app: &PlayerApp, key: &Key) -> Option<PlayerMsg> {
    use PlayerMsg as M;
    if key.is("ctrl+c") {
        return Some(M::Quit);
    }
    if app.keys_open {
        // The key sheet is modal: Escape, `?` or `q` close it and nothing else is heard.
        let plain = !key.ctrl && !key.alt && !key.meta;
        let closes = plain && matches!(key.name.as_str(), "escape" | "q" | "?");
        return closes.then_some(M::ToggleKeys);
    }
    if app.confirm_clear {
        return if key.is("escape") {
            Some(M::CancelClear)
        } else if key.is("enter") {
            Some(M::ConfirmClear)
        } else {
            None
        };
    }
    if key.ctrl || key.alt || key.meta {
        return None;
    }

    let queue = app.tab == PlayerTab::Queue;
    let on_selection = |act| app.selected_target().map(|t| M::Act(act, t));
    match (key.name.as_str(), key.shift) {
        ("escape", false) => Some(if app.can_back_out() {
            M::ClearFilter
        } else {
            M::Quit
        }),
        ("q", false) => Some(M::Quit),
        ("tab", false) | ("]", _) => Some(M::Tab(app.tab.turn(false))),
        ("tab", true) | ("[", _) => Some(M::Tab(app.tab.turn(true))),
        ("/", _) if !queue => Some(M::FocusFilter),
        ("?", _) => Some(M::ToggleKeys),

        ("j" | "down", false) => Some(M::Move(Nav::Down)),
        ("k" | "up", false) => Some(M::Move(Nav::Up)),
        ("page_down", _) => Some(M::Move(Nav::PageDown)),
        ("page_up", _) => Some(M::Move(Nav::PageUp)),
        ("home", _) | ("g", false) => Some(M::Move(Nav::First)),
        ("end", _) | ("g", true) => Some(M::Move(Nav::Last)),

        ("enter", false) => on_selection(Act::Play),
        ("n", true) => on_selection(Act::PlayNext),
        ("a", false) if !queue => on_selection(Act::Append),
        ("d" | "delete", false) if queue => on_selection(Act::Remove),
        ("j", true) if queue => on_selection(Act::MoveDown),
        ("k", true) if queue => on_selection(Act::MoveUp),
        ("c", false) if queue => Some(M::AskClear),

        ("space", false) => Some(M::TogglePause),
        ("n", false) => Some(M::Next),
        ("b", false) => Some(M::Prev),
        ("x", false) => Some(M::Stop),
        ("left", false) => Some(M::Seek(Seek::By(-SEEK_MS))),
        ("right", false) => Some(M::Seek(Seek::By(SEEK_MS))),
        ("-", _) => Some(M::Volume(Volume::By(-VOLUME_STEP))),
        ("+" | "=", _) => Some(M::Volume(Volume::By(VOLUME_STEP))),
        ("s", false) => Some(M::Shuffle),
        ("r", false) => Some(M::CycleRepeat),
        ("r", true) => Some(M::Refresh),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::player::Target;

    fn key(name: &str) -> Key {
        Key::named(name)
    }

    fn shifted(name: &str) -> Key {
        Key {
            shift: true,
            text: Some(name.to_uppercase()),
            ..Key::named(name)
        }
    }

    fn app_on(tab: PlayerTab) -> PlayerApp {
        let mut app = PlayerApp::new("", tab);
        app.library.sel_release = Some(7);
        app.library.sel_track = Some(9);
        app.tab = tab;
        app
    }

    #[test]
    fn shifted_letters_arrive_as_a_lowercase_name_with_shift() {
        let app = app_on(PlayerTab::Releases);
        assert!(matches!(
            map_key(&app, &shifted("r")),
            Some(PlayerMsg::Refresh)
        ));
        assert!(matches!(
            map_key(&app, &shifted("n")),
            Some(PlayerMsg::Act(Act::PlayNext, Target::Release(7)))
        ));
        // Unshifted `n` and `r` keep their own meanings.
        assert!(matches!(map_key(&app, &key("n")), Some(PlayerMsg::Next)));
        assert!(matches!(
            map_key(&app, &key("r")),
            Some(PlayerMsg::CycleRepeat)
        ));
        assert!(matches!(
            map_key(&app, &shifted("g")),
            Some(PlayerMsg::Move(Nav::Last))
        ));
    }

    #[test]
    fn symbols_match_with_or_without_shift() {
        let app = app_on(PlayerTab::Tracks);
        for shift in [false, true] {
            for name in ["+", "="] {
                let k = Key {
                    shift,
                    ..Key::named(name)
                };
                assert!(
                    matches!(map_key(&app, &k), Some(PlayerMsg::Volume(Volume::By(d))) if d > 0.0),
                    "{name} shift={shift}"
                );
            }
        }
    }

    #[test]
    fn queue_editing_keys_only_act_on_the_queue_tab() {
        let mut app = app_on(PlayerTab::Releases);
        assert!(map_key(&app, &key("d")).is_none());
        assert!(map_key(&app, &shifted("j")).is_none());
        assert!(map_key(&app, &key("c")).is_none());

        app.tab = PlayerTab::Queue;
        assert!(map_key(&app, &key("a")).is_none());
        assert!(map_key(&app, &key("/")).is_none());
        // With an empty queue there is nothing selected to act on.
        assert!(map_key(&app, &key("d")).is_none());
        assert!(matches!(
            map_key(&app, &key("c")),
            Some(PlayerMsg::AskClear)
        ));
    }

    #[test]
    fn escape_backs_out_one_layer_at_a_time() {
        let mut app = app_on(PlayerTab::Releases);
        assert!(matches!(
            map_key(&app, &key("escape")),
            Some(PlayerMsg::Quit)
        ));

        app.filter = super::super::filter::Filter::new("bach");
        assert!(matches!(
            map_key(&app, &key("escape")),
            Some(PlayerMsg::ClearFilter)
        ));

        // A filter the Queue tab does not show is not a layer there.
        app.tab = PlayerTab::Queue;
        assert!(matches!(
            map_key(&app, &key("escape")),
            Some(PlayerMsg::Quit)
        ));

        app.confirm_clear = true;
        assert!(matches!(
            map_key(&app, &key("escape")),
            Some(PlayerMsg::CancelClear)
        ));
        assert!(map_key(&app, &key("space")).is_none());
    }

    #[test]
    fn the_filter_field_takes_text_and_leaves_on_enter_or_escape() {
        let typed = Key {
            text: Some("é".into()),
            ..Key::named("é")
        };
        assert!(matches!(
            filter_key(&typed),
            Some(PlayerMsg::Filter(FilterEdit::Insert(s))) if s == "é"
        ));
        let space = Key {
            text: Some(" ".into()),
            ..Key::named("space")
        };
        assert!(matches!(
            filter_key(&space),
            Some(PlayerMsg::Filter(FilterEdit::Insert(s))) if s == " "
        ));
        assert!(matches!(
            filter_key(&key("enter")),
            Some(PlayerMsg::Filter(FilterEdit::Apply))
        ));
        assert!(matches!(
            filter_key(&key("escape")),
            Some(PlayerMsg::Filter(FilterEdit::Revert))
        ));
        assert!(matches!(
            filter_key(&Key {
                ctrl: true,
                ..Key::named("c")
            }),
            Some(PlayerMsg::Quit)
        ));
    }
}
