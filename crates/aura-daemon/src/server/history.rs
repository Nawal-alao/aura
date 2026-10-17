//! Loading a room's recent past when a client opens it.
//!
//! A client attaching mid-sync has missed everything since the daemon started,
//! so opening a room pages backwards through `/messages` rather than trusting
//! the sync store, which may hold nothing at all for a quiet room. The same
//! machinery answers a reader scrolling past the top: the pagination token from
//! the last page is kept per room, so a later request continues where that one
//! stopped instead of re-fetching the newest rows.

use aura_core::Event;
use matrix_sdk::Client;
use matrix_sdk::room::MessagesOptions;
use matrix_sdk::ruma::UInt;

use crate::messages;

use super::lookup;

/// How many past messages a room switch loads.
pub(super) const BACKFILL_LIMIT: u64 = 50;

/// How many `/messages` pages one room switch may consume.
///
/// Fifty events is not fifty messages: in a room where joins outnumber chat
/// (Matrix Community, any busy space) a single page can be fifty
/// `m.room.member` rows and nothing else, and stopping there shows an empty
/// timeline in a room that is very much alive. Paging keeps the count in
/// messages instead of events, capped so a pathological room cannot turn one
/// switch into an unbounded burst of requests.
const BACKFILL_PAGES: u32 = 10;

/// A batch of history plus the token to reach the page before it.
///
/// `next` is `None` at the start of the room's accessible timeline, which is
/// what tells the TUI to stop offering to load older messages.
pub(super) struct Pages {
    pub events: Vec<Event>,
    pub next: Option<String>,
}

/// The `/messages` query for a room the TUI just opened.
///
/// Factored out so the direction and the (absence of a) start token can be
/// asserted: `from` wants a pagination token, and passing an event id instead is
/// the kind of mistake that compiles, reads plausibly, and comes back as an empty
/// timeline rather than as an error. Only the first page has no token; the
/// backfill loop threads the previous response's `end` into later calls.
pub(super) fn history_options() -> MessagesOptions {
    let mut options = MessagesOptions::backward();
    // `limit` is a public field, not a builder method, and the struct is
    // `#[non_exhaustive]`, so it has to be mutated after construction.
    options.limit = UInt::new(BACKFILL_LIMIT).expect("50 is a safe JS integer");
    options
}

/// Loads recent history for a room the TUI just opened.
///
/// `/messages` rather than the event cache: the cache only holds what `/sync`
/// has seen, so a client attaching on Monday morning would see no history at all
/// for a quiet room -- the preview line from the room list and nothing else.
/// Backward from the end of the accessible timeline, paging while the rows so
/// far hold fewer than [`BACKFILL_LIMIT`] messages (see [`BACKFILL_PAGES`]).
pub(super) async fn backfill(client: &Client, room_id: &str) -> anyhow::Result<Pages> {
    pages(client, room_id, None, false).await
}

/// Loads the page before the one the last request stopped at.
///
/// `from` is the token the daemon stashed there, so the reader scrolling to the
/// top of a long room pages into its past one batch at a time instead of
/// re-fetching the newest page forever.
pub(super) async fn older(client: &Client, room_id: &str, from: String) -> anyhow::Result<Pages> {
    pages(client, room_id, Some(from), true).await
}

/// Fetches up to [`BACKFILL_LIMIT`] messages ending at `from` (or the newest
/// event when `from` is `None`), and reports the token for the page before.
async fn pages(
    client: &Client,
    room_id: &str,
    from: Option<String>,
    older: bool,
) -> anyhow::Result<Pages> {
    let Some(room) = lookup(client, room_id) else {
        anyhow::bail!("cannot load history for {room_id}: the room is not joined");
    };
    let own_user_id = client.user_id().map_or("", |id| id.as_str());

    // Pages arrive newest-first, each older than the last: keeping the rendered
    // rows in arrival order and reversing once at the end yields oldest-first.
    let mut rendered_rows: Vec<messages::Rendered> = Vec::new();
    let mut message_rows = 0usize;
    let mut from = from;

    for page in 0..BACKFILL_PAGES {
        let mut options = history_options();
        options.from = from.clone();
        let batch = match room.messages(options).await {
            Ok(batch) => batch,
            // Without a first page there is no history to show at all, so the
            // error is the answer. A later page failing only means the room is
            // shorter than asked for in an unusual way: keep what is already
            // loaded rather than throwing it away.
            Err(error) if page == 0 => return Err(error.into()),
            Err(error) => {
                tracing::warn!(%error, room_id, "history pagination stopped early");
                break;
            }
        };

        // An empty chunk is the end of the accessible history: there is nothing
        // behind it to ask for, so no token is worth keeping.
        from = if batch.chunk.is_empty() {
            None
        } else {
            batch.end
        };
        for event in &batch.chunk {
            let Some(rendered) = messages::render_event(room_id, event, own_user_id) else {
                continue;
            };
            if let messages::Rendered::Row(message) = &rendered
                && message.has_body()
            {
                message_rows += 1;
            }
            rendered_rows.push(rendered);
        }

        if message_rows as u64 >= BACKFILL_LIMIT || batch.chunk.is_empty() || from.is_none() {
            break;
        }
    }

    rendered_rows.reverse();

    // Rows first, edits after: an edit can only rewrite a row, and handing them
    // over in the other order would leave the TUI queueing an edit for a line it
    // is about to receive anyway.
    let mut events = Vec::new();
    let mut messages = Vec::new();
    let mut edits = Vec::new();
    for rendered in rendered_rows {
        match rendered {
            messages::Rendered::Row(message) if message.has_body() => messages.push(message),
            messages::Rendered::Edit(edit) => edits.push(edit),
            // A blank row, or a reaction: the reader's own reactions are not
            // part of history, and a blank row is nothing to prepend.
            _ => {}
        }
    }

    tracing::debug!(
        room_id,
        count = messages.len(),
        edits = edits.len(),
        more = from.is_some(),
        "backfilled history"
    );
    let rows: Vec<_> = messages
        .iter()
        .map(messages::Message::to_timeline_message)
        .collect();
    if older {
        events.push(Event::HistoryPage {
            room_id: room_id.to_string(),
            messages: rows,
            more: from.is_some(),
        });
    } else {
        events.push(Event::History {
            room_id: room_id.to_string(),
            messages: rows,
        });
    }
    events.extend(edits.into_iter().map(|edit| edit.to_event()));
    Ok(Pages { events, next: from })
}
