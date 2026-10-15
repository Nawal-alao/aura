//! Fixture data for `--preview`.
//!
//! The point is to see the layout without a Matrix account: theme, borders,
//! alignment, colour roles, wrapping, empty states, the composer. Not to
//! exercise the daemon, which needs a real session to be worth testing.
//!
//! Timestamps are relative to now rather than hardcoded, so the "3m" in a
//! preview is plausible whenever it is run.
//!
//! A preview that quietly turned into a live session would be the worst outcome:
//! the user would read the numbers on screen as the daemon's. So the preview is
//! only ever a starting point, and the first real snapshot from a daemon
//! replaces all of it.

use std::time::{SystemTime, UNIX_EPOCH};

use aura_core::{RoomCounts, RoomKind, RoomSummary, Status};

use crate::ui::{App, Connection, Message};

/// Seconds since the epoch, tolerating a clock before 1970.
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

/// The rooms, worst-news-first so the preview exercises the ordering the daemon
/// would have produced: a mention, a busy direct, a quiet one, and a muted room
/// that should be visibly deprioritised.
///
/// The first three rows are also the sidebar's tree: a space heading with two
/// rooms nested under it, so the indent and the folder glyph are on screen
/// without a Matrix account.
fn rooms(clock: u64) -> Vec<RoomSummary> {
    vec![
        RoomSummary {
            room_id: "!aura-demo-projets:matrix.org".to_string(),
            name: "Projets".to_string(),
            kind: RoomKind::Group,
            counts: RoomCounts::default(),
            last_activity: clock - 45,
            notification_count: 0,
            preview: String::new(),
            is_space: true,
            depth: 0,
            ..Default::default()
        },
        RoomSummary {
            room_id: "!aura-demo-general:matrix.org".to_string(),
            name: "Aura — développement".to_string(),
            kind: RoomKind::Group,
            counts: RoomCounts {
                unread: 7,
                mentions: 1,
                pending_echo: 0,
            },
            last_activity: clock - 45,
            notification_count: 7,
            preview: "je relance le build, ça prend 4 min".to_string(),
            topic: "Développement d'Aura : le client Matrix TUI, en Rust".to_string(),
            members: 42,
            encrypted: true,
            join_rule: "invite".to_string(),
            is_space: false,
            depth: 1,
            ..Default::default()
        },
        RoomSummary {
            room_id: "!aura-demo-random:matrix.org".to_string(),
            name: "random".to_string(),
            kind: RoomKind::Group,
            counts: RoomCounts {
                unread: 41,
                mentions: 0,
                pending_echo: 0,
            },
            last_activity: clock - 7200,
            notification_count: 41,
            preview: "quelqu'un a vu passer la tornade ?".to_string(),
            is_space: false,
            depth: 1,
            ..Default::default()
        },
        RoomSummary {
            room_id: "@ana:matrix.org".to_string(),
            name: "Ana".to_string(),
            kind: RoomKind::Direct,
            counts: RoomCounts {
                unread: 2,
                mentions: 0,
                pending_echo: 0,
            },
            last_activity: clock - 600,
            notification_count: 2,
            preview: "tu viens au café demain ?".to_string(),
            members: 2,
            encrypted: true,
            is_space: false,
            depth: 0,
            ..Default::default()
        },
        RoomSummary {
            room_id: "@brune:matrix.org".to_string(),
            name: "Brune".to_string(),
            kind: RoomKind::Direct,
            counts: RoomCounts {
                unread: 0,
                mentions: 0,
                pending_echo: 0,
            },
            last_activity: clock - 86400,
            notification_count: 0,
            preview: "👍".to_string(),
            is_space: false,
            depth: 0,
            ..Default::default()
        },
        RoomSummary {
            room_id: "!aura-demo-newsletter:matrix.org".to_string(),
            name: "Rust Weekly".to_string(),
            kind: RoomKind::LowPriority,
            counts: RoomCounts {
                unread: 128,
                mentions: 0,
                pending_echo: 0,
            },
            last_activity: clock - 172800,
            notification_count: 0,
            preview: "This week in Rust — async closures, and a lot of argument".to_string(),
            is_space: false,
            depth: 0,
            ..Default::default()
        },
    ]
}

/// Timelines for the rooms a reviewer would look at first: one with a mention, a
/// conversation with enough length to check wrapping and the scrollback
/// indicator, and one empty room so the "no messages yet" state is visible too.
/// A reply: an answer, plus the reference it is answering. The reference is a
/// real quote line with an author of its own, which `msg` never produces, so the
/// quoted-reference rendering is reachable in preview rather than only in a
/// live room.
fn quote(
    sender: &str,
    body: &str,
    timestamp: u64,
    is_own: bool,
    quoted_author: &str,
    quoted_body: &str,
) -> Message {
    let mut answer = msg(sender, body, timestamp, is_own);
    answer.reply = Some(aura_core::ReplyQuote {
        in_reply_to: "$aura-demo-quoted".into(),
        author: Some(quoted_author.into()),
        body: Some(quoted_body.into()),
    });
    answer
}

fn timelines(clock: u64) -> Vec<(&'static str, Vec<Message>)> {
    let general = vec![
        msg(
            "ana",
            "il faut aussi gérer le cas où le daemon est pas lancé",
            clock - 900,
            false,
        ),
        msg("brune", "et si le socket tombe ?", clock - 800, false),
        msg(
            "ana",
            "on garde la dernière room connue, comme ça le TUI bouge pas",
            clock - 700,
            false,
        ),
        msg(
            "moi",
            "ça marche, j'ai propagé le focused_room au focus event",
            clock - 620,
            true,
        ),
        msg("ana", "et l'aperçu ?", clock - 300, false),
        msg(
            "moi",
            "en cours, c'est du `status.json` statique, rien à voir avec Matrix",
            clock - 240,
            true,
        ),
        // A reply, so the whole quoted-reference path -- the glyph, the rail a
        // long quote continues on, and the colours -- is something a reviewer
        // can look at without a daemon. The quoted line is deliberately long
        // enough to need its second row, because that row is the one that
        // carries the alignment.
        quote(
            "moi",
            "je regarde ça : on garde la dernière room connue, comme ça le TUI bouge pas",
            clock - 200,
            true,
            "brune",
            "il faut garder la dernière room connue pour que le TUI ne bouge pas entre deux redemarrages du daemon",
        ),
        msg(
            "ana",
            "@moi:matrix.org t'as vu le runtime warning sur le delegate ?",
            clock - 45,
            false,
        ),
    ];

    let ana = vec![
        msg("ana", "salut !", clock - 540, false),
        msg("moi", "salut, j'ai lu ton PR", clock - 480, true),
        msg(
            "ana",
            "merci ! le gros du travail c'était de sortir la logique de sync du \
             serveur pour que le TUI puisse l'afficher sans rien attendre",
            clock - 420,
            false,
        ),
        msg(
            "moi",
            "c'est exactement pour ça que je préfère le status.json",
            clock - 360,
            true,
        ),
        msg("ana", "tu viens au café demain ?", clock - 300, false),
    ];

    vec![
        ("!aura-demo-general:matrix.org", general),
        ("@ana:matrix.org", ana),
        // Deliberately no timeline for random, Brune or the newsletter: those
        // rooms render their empty state.
    ]
}

fn msg(sender: &str, body: &str, timestamp: u64, is_own: bool) -> Message {
    Message {
        // A real-looking id so the preview exercises the same merge path a live
        // session does; nothing renders it.
        event_id: format!("$preview-{timestamp}-{sender}"),
        sender: sender.to_string(),
        body: body.to_string(),
        timestamp,
        decrypted: true,
        is_own,
        thread_root: None,
        mxc_uri: None,
        file_name: None,
        reply: None,
        reactions: Vec::new(),
    }
}

/// Fills `app` with the fixture and marks it as a preview.
///
/// `App::new` stays the only constructor for a live session, so there is exactly
/// one place that decides a preview is what you are looking at.
pub fn load(app: &mut App) {
    let clock = now();
    let rooms = rooms(clock);

    let mut status = Status {
        revision: 1,
        // `connected` drives the bar badge. False here is the honest value: this
        // data did not come from a daemon. The TUI's own connection indicator says
        // "preview" instead.
        connected: false,
        client_attached: false,
        last_sync: clock - 30,
        totals: RoomCounts::default(),
        rooms,
        // A preview has no account to show; the header falls back to the app
        // name, which is exactly what a fixture should look like. The phase is
        // explicitly not Live: nothing here came from a sync.
        user_id: String::new(),
        phase: aura_core::Phase::Connecting,
        step: aura_core::SyncStep::Connecting,
        cached: false,
        warnings: vec!["aperçu : données fictives, aucun daemon connecté".to_string()],
    };
    status.recompute_totals();

    app.set_status(status);

    // Opening on the timeline rather than the room list: that is the view that has
    // to fit, and it is where the clocks, wrapping and the empty states are.
    // `i` reveals the composer from here.
    for (room_id, messages) in timelines(clock) {
        for message in messages {
            app.push_message(message, room_id);
        }
    }
    // Land on a conversation, not on the space heading that owns it: the first
    // fixture room is the space, and selecting it opens an empty timeline that
    // reads as a bug. Fall back to the first room with a timeline, then to the
    // first non-space room.
    let first = app
        .status
        .rooms
        .iter()
        .find(|room| !room.is_space && app.messages(&room.room_id).is_some())
        .or_else(|| app.status.rooms.iter().find(|room| !room.is_space))
        .map(|room| room.room_id.clone());
    if let Some(room_id) = first.as_deref() {
        app.select_room(room_id);
    }

    // A room caught mid-load, so the loading skeleton is reachable without a
    // daemon. The clock is backdated past the delay: a preview has no request in
    // flight to advance it, and a real start time would sit in the "nothing
    // yet" window forever. The room is otherwise left without messages, which is
    // the same thing to everything but the placeholder.
    app.history_loads.insert(
        "!aura-demo-random:matrix.org".to_string(),
        crate::ui::HistoryLoad::Loading {
            started: std::time::Instant::now()
                - crate::ui::HISTORY_GHOST_DELAY
                - std::time::Duration::from_millis(50),
        },
    );

    app.set_connection(Connection::Preview);

    // Short on purpose. The bar has to hold the hints as well, and an earlier
    // banner spelled out "— q pour quitter" back when the only way out on
    // screen was Ctrl-c; `q/Ctrl-c quit` is a hint now. The rooms being
    // fictional is the header's job, which already says "preview".
    app.ask("aperçu : rien n'est envoyé".to_string());
}

/// An app ready to preview, for tests.
#[cfg(test)]
pub fn app(theme: aura_theme::Theme) -> App {
    let mut app = App::new(theme, Status::default());
    load(&mut app);
    app
}

#[cfg(test)]
mod tests {
    use super::*;

    fn previewed() -> App {
        app(aura_theme::Theme::default())
    }

    #[test]
    fn a_preview_fills_the_room_list() {
        let app = previewed();
        assert_eq!(app.status.rooms.len(), 6, "several rooms to look at");
        assert!(
            app.status.rooms[0].is_space && app.status.rooms[1].depth == 1,
            "and the fixture carries the tree: a space with a room under it"
        );
        assert!(matches!(app.connection, Connection::Preview));
        assert_eq!(app.status.revision, 1);
    }

    #[test]
    fn preview_totals_agree_with_the_rooms() {
        // The badge must not disagree with the list, even in a preview: the code
        // that recomputes it is the same code a real snapshot goes through.
        let app = previewed();
        let sum: u64 = app.status.rooms.iter().map(|room| room.counts.unread).sum();
        assert_eq!(app.status.totals.unread, sum);
        assert!(
            app.status.totals.mentions > 0,
            "at least one mention so the urgent styling shows"
        );
    }

    #[test]
    fn every_fixture_timeline_is_chronological() {
        // Messages are drawn oldest first, so a fixture that is not ordered makes
        // it impossible to tell a rendering bug from scrambled data. Caught once:
        // the last message of a conversation was still the oldest.
        let app = previewed();
        let mut checked = 0;
        for (room_id, messages) in &app.timelines {
            let stamps: Vec<u64> = messages.iter().map(|m| m.timestamp).collect();
            assert!(
                stamps.windows(2).all(|pair| pair[0] <= pair[1]),
                "{room_id} is out of order: {stamps:?}"
            );
            checked += 1;
        }
        assert!(checked >= 2, "more than one room to check");
    }

    #[test]
    fn preview_timestamps_are_in_the_past() {
        let app = previewed();
        for room in &app.status.rooms {
            assert!(
                room.last_activity <= now(),
                "{} is in the future",
                room.name
            );
        }
    }

    #[test]
    fn the_busiest_rooms_carry_timelines_and_some_do_not() {
        let app = previewed();
        let general = "!aura-demo-general:matrix.org";
        assert!(app.messages(general).is_some_and(|msgs| msgs.len() >= 5));
        // A room with no messages is a real state worth previewing.
        assert!(
            app.messages("!aura-demo-random:matrix.org").is_none(),
            "the random room is left empty on purpose"
        );
    }

    #[test]
    fn a_preview_shows_a_room_caught_loading() {
        // The skeleton is otherwise only reachable behind a daemon that is slow
        // to answer, so the fixture keeps one room mid-load: a reviewer can see
        // the loading state without waiting on a homeserver.
        use crate::ui::test_util::buffer_text;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let mut app = previewed();
        app.spinner_unicode = true;
        assert!(app.select_room("!aura-demo-random:matrix.org"));
        assert!(!app.has_history("!aura-demo-random:matrix.org"));

        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::draw(frame, &mut app))
            .unwrap();
        let rendered = buffer_text(&terminal);
        assert!(
            rendered.contains('█'),
            "the loading room draws its skeleton:\n{rendered}"
        );
        assert!(
            app.is_animating(),
            "and the open loading room keeps the frame ticking"
        );
    }

    #[test]
    fn a_preview_is_not_claiming_to_be_connected() {
        // Otherwise the bar badge would show a real unread count for data that
        // came from nowhere.
        let app = previewed();
        assert!(!app.status.connected);
        assert!(app.status.warnings.iter().any(|w| w.contains("aperçu")));
    }
}
