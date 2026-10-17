//! Inline images for the timeline.
//!
//! The TUI holds no access token and cannot fetch Matrix media itself, so the
//! bytes arrive from the daemon: a [`Command::FetchMedia`](aura_core::Command)
//! makes the daemon download (and decrypt) the attachment to a local file and
//! answer with its path. This module turns that path into something drawable.
//!
//! Drawing an image inside a ratatui `Frame` is impossible -- ratatui only knows
//! about cells of text -- so the image is an overlay: the timeline reserves blank
//! rows for it, and after the frame is flushed the escape sequences are written
//! directly. The Kitty Graphics Protocol is the only backend wired up; a terminal
//! without it simply shows the attachment label.
//!
//! Decoding happens once, when the file arrives, and the downscaled PNG bytes are
//! kept in memory. A draw pass must never touch the disk: it only reads what is
//! already here.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use image::GenericImageView;

/// Largest dimension an image is downscaled to before it is kept. Bigger than
/// any terminal will show, small enough that a chat full of photos stays cheap.
const MAX_DIM: u32 = 1000;

/// Most cells an image may occupy on screen, so a tall photo cannot push the
/// whole conversation off the pane.
const MAX_COLS: u16 = 48;
const MAX_ROWS: u16 = 24;

/// A terminal cell is about twice as tall as it is wide, so a pixel aspect ratio
/// has to be halved to come out square in cells.
const CELL_ASPECT: f64 = 2.0;

/// Kitty's maximum payload per escape sequence, matching the reference client.
const CHUNK: usize = 4096;

/// What a terminal can do with images.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Graphics {
    Kitty,
    None,
}

impl Graphics {
    /// Detects the terminal from the environment. Only Kitty-protocol terminals
    /// are recognised: the graphics protocol is the one this module emits.
    pub fn detect() -> Self {
        let term = std::env::var("TERM").unwrap_or_default();
        if term.contains("kitty")
            || term.contains("wezterm")
            || term.contains("ghostty")
            || std::env::var_os("KITTY_WINDOW_ID").is_some()
            || std::env::var_os("KONSOLE_VERSION").is_some()
        {
            Graphics::Kitty
        } else {
            Graphics::None
        }
    }
}

/// Whether the current terminal can show inline images at all. Checked once when
/// a request would be made, so a terminal without support never pays for the
/// download.
pub fn supported() -> bool {
    Graphics::detect() == Graphics::Kitty
}

struct Loaded {
    /// PNG bytes, re-encoded from whatever the daemon delivered.
    data: Vec<u8>,
    width: u32,
    height: u32,
    /// Stable id handed to Kitty so a redraw replaces the same image rather than
    /// stacking a second copy on top of it.
    id: u32,
}

/// An image to write after a frame has been flushed.
#[derive(Debug, Clone)]
pub struct Placement {
    pub image_id: u32,
    pub x: u16,
    pub y: u16,
    pub cols: u16,
    pub rows: u16,
    /// Whether the pixel data still has to be sent. Kitty keeps the data after
    /// a placement is deleted, so only the first placement of an id carries the
    /// payload; later frames re-display it with a handful of bytes.
    pub transmit: bool,
    pub data: Vec<u8>,
    /// The part of the image this placement shows, in source pixels. Kitty
    /// scales that rectangle into the `cols` by `rows` box, so a picture whose
    /// rows have scrolled outside the pane is cropped rather than squeezed: the
    /// visible rows keep the size they would have had whole.
    pub src_width: u32,
    pub src_height: u32,
    /// Source rows cut off above the rectangle.
    pub src_y: u32,
}

impl Placement {
    /// Whether this placement shows the terminal exactly the same picture as
    /// `other`.
    ///
    /// Deliberately about the *geometry* and not about the bytes: `transmit` and
    /// `data` describe whether the image still has to be uploaded, which is true
    /// on the first frame only, and comparing them would make every frame look
    /// like a change. What the terminal actually shows -- which image, where,
    /// how big, and how much of it -- is what has to be identical for skipping
    /// the write to be safe.
    pub fn same_picture(&self, other: &Self) -> bool {
        self.image_id == other.image_id
            && self.x == other.x
            && self.y == other.y
            && self.cols == other.cols
            && self.rows == other.rows
            && self.src_width == other.src_width
            && self.src_height == other.src_height
            && self.src_y == other.src_y
    }
}

/// Whether two sets of placements put the same pictures in the same cells.
pub fn unchanged(shown: &[Placement], wanted: &[Placement]) -> bool {
    shown.len() == wanted.len()
        && shown
            .iter()
            .zip(wanted)
            .all(|(here, there)| here.same_picture(there))
}

/// Where an image goes and how much of it shows, in cell units.
///
/// `rows` is the whole image; `top_row` is where the visible slice starts within
/// it and `rows_here` how tall that slice is. Only the slice is drawn, so an
/// image half out of the pane is a full-scale image with a piece missing, never
/// the whole picture squeezed into the rows that happen to be left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    pub x: u16,
    pub y: u16,
    pub cols: u16,
    pub rows: u16,
    pub top_row: u16,
    pub rows_here: u16,
}

/// Decoded images, keyed by their `mxc://` address.
#[derive(Default)]
pub struct ImageCache {
    loaded: HashMap<String, Loaded>,
    /// URIs already asked of the daemon, so a redraw does not ask again.
    requested: HashSet<String>,
    /// URIs that could not be fetched or decoded. Not retried: a broken link or
    /// a non-image file would otherwise be requested on every single frame.
    failed: HashSet<String>,
    /// Image ids whose bytes the terminal has already been handed.
    sent: HashSet<u32>,
    next_id: u32,
}

impl ImageCache {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            ..Self::default()
        }
    }

    /// Whether the decoded bytes for `mxc` are ready to draw.
    #[cfg(test)]
    pub fn has(&self, mxc: &str) -> bool {
        self.loaded.contains_key(mxc)
    }

    /// Reserves `mxc` for a fetch, unless it is already loaded, requested or
    /// known-bad. Returns false when there is nothing to ask for.
    pub fn mark_requested(&mut self, mxc: &str) -> bool {
        if self.loaded.contains_key(mxc)
            || self.requested.contains(mxc)
            || self.failed.contains(mxc)
        {
            return false;
        }
        self.requested.insert(mxc.to_string());
        true
    }

    /// Records a fetch that will never succeed, so it is not asked for again.
    pub fn mark_failed(&mut self, mxc: &str) {
        self.failed.insert(mxc.to_string());
    }

    /// Decodes a downloaded file and keeps a downscaled PNG of it.
    ///
    /// Returns whether the image is now drawable. A file that is not an image --
    /// an attachment whose "image" label was wrong, or a truncated download --
    /// lands in `failed` rather than being retried forever.
    pub fn load(&mut self, mxc: &str, path: &Path) -> bool {
        if self.loaded.contains_key(mxc) {
            return true;
        }
        // Read the bytes and sniff the format instead of `image::open`: the
        // daemon's cache names a file `attachment-<hash>` with no extension, and
        // `image::open` picks the decoder from the extension alone -- it fails
        // outright on a valid PNG it cannot name. The magic bytes never lie.
        let Ok(bytes) = std::fs::read(path) else {
            self.mark_failed(mxc);
            return false;
        };
        let Ok(image) = image::load_from_memory(&bytes) else {
            self.mark_failed(mxc);
            return false;
        };
        let image = downscale(image);
        let (width, height) = image.dimensions();

        let mut data = Vec::new();
        if image
            .write_to(
                &mut std::io::Cursor::new(&mut data),
                image::ImageFormat::Png,
            )
            .is_err()
        {
            self.mark_failed(mxc);
            return false;
        }

        let id = self.next_id;
        self.next_id += 1;
        self.loaded.insert(
            mxc.to_string(),
            Loaded {
                data,
                width,
                height,
                id,
            },
        );
        true
    }

    /// The cell size to draw `mxc` at, given how many columns the timeline has.
    ///
    /// Width is the binding constraint -- the pane is what it is -- and the rows
    /// follow from the pixel aspect ratio, clamped so a panoramic image stays a
    /// sliver rather than a few hundred rows.
    pub fn cell_size(&self, mxc: &str, available_cols: u16) -> Option<(u16, u16)> {
        let loaded = self.loaded.get(mxc)?;
        let cols = available_cols.clamp(1, MAX_COLS);
        let rows =
            (cols as f64 * loaded.height as f64 / loaded.width as f64 / CELL_ASPECT).round() as u16;
        Some((cols, rows.clamp(1, MAX_ROWS)))
    }
    /// Builds the overlay for one image at an absolute screen position.
    ///
    /// `rows_here` is how many of the image's `rows` are actually on screen, and
    /// `top_row` which of them the pane starts at. Only the visible part is
    /// placed: the source rectangle skips the rows that scrolled out above the
    /// pane and carries only those below it, and the destination height shrinks
    /// to match, so an image that has not fully arrived keeps exactly the size
    /// it would have had whole. The first placement of an image carries
    /// `transmit` so `paint` sends the bytes; from then on the terminal already
    /// holds them and only the position has to be restated, which is what keeps a
    /// full-speed redraw cheap.
    pub(crate) fn placement(&mut self, mxc: &str, geometry: Geometry) -> Option<Placement> {
        let loaded = self.loaded.get(mxc)?;
        // The bytes are cloned only when they are about to be written out: a
        // redraw re-positions an image the terminal already holds, and copying
        // a payload nobody will read is pure waste at twenty frames a second.
        let transmit = self.sent.insert(loaded.id);
        let data = if transmit {
            loaded.data.clone()
        } else {
            Vec::new()
        };
        // The image is `rows` cell rows tall in total, of which `rows_here` are
        // in the pane. Scaling that ratio into pixels is what keeps the crop
        // proportional: a third of the rows is a third of the picture, so the
        // part that is drawn stays at the scale it would have had whole.
        let pixel_rows = |count: u16| -> u32 {
            (count as u64 * loaded.height as u64 / geometry.rows.max(1) as u64) as u32
        };
        Some(Placement {
            image_id: loaded.id,
            x: geometry.x,
            y: geometry.y,
            cols: geometry.cols,
            rows: geometry.rows_here,
            transmit,
            data,
            src_width: loaded.width,
            src_height: pixel_rows(geometry.rows_here),
            src_y: pixel_rows(geometry.top_row),
        })
    }
}

/// Shrinks an image that is larger than [`MAX_DIM`] on its longest side.
fn downscale(image: image::DynamicImage) -> image::DynamicImage {
    let (width, height) = image.dimensions();
    if width <= MAX_DIM && height <= MAX_DIM {
        return image;
    }
    image.thumbnail(MAX_DIM, MAX_DIM)
}

/// Writes every overlay after a frame has been flushed.
///
/// The previous placements are deleted first (`d=a`, which keeps the pixel data
/// in the terminal): when the timeline scrolls, an image drawn for a row that has
/// moved away would otherwise linger, because ratatui only rewrites the text
/// cells and knows nothing about the overlay.
///
/// Deleting *placements* rather than *images* is the point: a redraw can happen
/// twenty times a second, and re-sending each PNG every time floods the terminal
/// with megabytes and tears the screen apart. Kitty holds the decoded image from
/// the first transmission, so a later frame only re-states where it goes.
pub fn paint(output: &mut impl Write, placements: &[Placement]) -> std::io::Result<()> {
    write!(output, "\x1b_Ga=d,d=a,q=2\x1b\\")?;
    for placement in placements {
        // Kitty positions by cell, 1-based.
        write!(output, "\x1b[{};{}H", placement.y + 1, placement.x + 1)?;
        // The whole image must be sent before any other graphics escape, so the
        // payload goes out in one piece, ahead of the placement that shows it.
        if placement.transmit {
            write!(output, "{}", transmit(placement.image_id, &placement.data))?;
        }
        // `C=1` leaves the cursor alone: an ordinary put moves it past the image,
        // which ratatui's own bookkeeping does not know about. `z=-1` puts the
        // image *under* the text, so a selection highlight or a stray character
        // stays legible over it instead of being swallowed. The source rectangle
        // (`x,y,w,h`, in pixels) is what crops rather than stretches: an image
        // whose rows scrolled out shows the part that is still in the pane, at
        // the size it would have had whole.
        write!(
            output,
            "\x1b_Ga=p,i={},c={},r={},x=0,y={},w={},h={},C=1,z=-1,q=2\x1b\\",
            placement.image_id,
            placement.cols,
            placement.rows,
            placement.src_y,
            placement.src_width,
            placement.src_height
        )?;
    }
    output.flush()
}

/// The Kitty escape sequence that hands the terminal one PNG, once.
///
/// Base64 data larger than one packet is chunked as the protocol requires: the
/// first chunk carries the action and every parameter, and `m=1` marks every
/// chunk but the last. No columns or rows here -- this only stores the image; the
/// placement says how big to show it.
fn transmit(id: u32, png: &[u8]) -> String {
    let encoded = BASE64.encode(png);
    let mut out = String::with_capacity(encoded.len() + 64);
    let mut chunks = encoded.as_bytes().chunks(CHUNK).peekable();
    let mut first = true;
    while let Some(chunk) = chunks.next() {
        let last = chunks.peek().is_none();
        let more = if last { 0 } else { 1 };
        let data = std::str::from_utf8(chunk).unwrap_or("");
        if first {
            // a=t transmits without displaying, f=100 PNG, q=2 suppresses the
            // acknowledgement.
            out.push_str(&format!("\x1b_Ga=t,f=100,i={id},q=2,m={more};{data}\x1b\\"));
            first = false;
        } else {
            out.push_str(&format!("\x1b_Gm={more};{data}\x1b\\"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_requested_image_is_not_requested_twice() {
        let mut cache = ImageCache::new();
        assert!(cache.mark_requested("mxc://a/1"));
        assert!(!cache.mark_requested("mxc://a/1"), "asked twice");
        cache.mark_failed("mxc://a/1");
        assert!(
            !cache.mark_requested("mxc://a/1"),
            "a known-bad image is not retried"
        );
    }

    #[test]
    fn a_non_image_file_fails_rather_than_being_retried() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("not-an-image.png");
        std::fs::write(&path, b"definitely not a PNG").unwrap();

        let mut cache = ImageCache::new();
        assert!(!cache.load("mxc://a/1", &path));
        assert!(!cache.has("mxc://a/1"));
        assert!(
            !cache.mark_requested("mxc://a/1"),
            "a failed decode is remembered, not re-asked"
        );
    }

    /// An attachment in a format the build does not decode -- AVIF, whose
    /// encoder is deliberately left out -- has to fail quietly. The fallback is
    /// the message's own "[image]" caption: the cache must not reserve rows for
    /// a picture that will never arrive, because a reserved block with no image
    /// is exactly the blank space (or endless spinner) this guards against.
    #[test]
    fn an_unsupported_format_fails_and_reserves_no_rows() {
        let dir = tempfile::tempdir().unwrap();
        // The daemon's cache names media `attachment-<hash>`, with no suffix.
        let path = dir.path().join("attachment-0123456789abcdef");
        // A real AVIF `ftyp` box: the magic-byte sniffer recognises it, but no
        // decoder is compiled in, so the load fails rather than half-succeeds.
        std::fs::write(&path, b"\x00\x00\x00\x18ftypavif\x00\x00\x00\x00").unwrap();

        let mut cache = ImageCache::new();
        assert!(!cache.load("mxc://a/avif", &path), "no decoder, no load");
        assert!(!cache.has("mxc://a/avif"));
        assert!(
            cache.cell_size("mxc://a/avif", 40).is_none(),
            "a failed image reserves no rows, so nothing waits on a spinner"
        );
        assert!(
            !cache.mark_requested("mxc://a/avif"),
            "and it is not requested again on every frame"
        );
    }

    /// The daemon caches media as `attachment-<hash>`, with no file extension.
    /// The format must come from the bytes, not the name: `image::open` reads a
    /// valid PNG as "format could not be determined" and every image silently
    /// fails to load, which is exactly the "images never show" bug.
    #[test]
    fn a_decodable_image_loads_without_a_file_extension() {
        let dir = tempfile::tempdir().unwrap();
        // Save with a suffix so the encoder knows the format, then rename it
        // away, exactly as the daemon's `attachment-<hash>` cache does.
        let named = dir.path().join("tmp.png");
        image::RgbImage::new(30, 20).save(&named).unwrap();
        let bare = dir.path().join("attachment-0123456789abcdef");
        std::fs::rename(&named, &bare).unwrap();
        assert_eq!(bare.extension(), None, "the fixture has no suffix");

        let mut cache = ImageCache::new();
        assert!(
            cache.load("mxc://a/photo", &bare),
            "a PNG loaded by content does not need an extension"
        );
        assert!(cache.has("mxc://a/photo"));
    }

    #[test]
    fn cell_size_follows_the_aspect_ratio_and_stays_bounded() {
        let mut cache = ImageCache::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.png");
        // A 100x50 PNG: twice as wide as tall, so half as many rows as columns
        // after the cell-aspect correction (a cell is two pixels tall).
        let img = image::RgbImage::new(100, 50);
        img.save(&path).unwrap();
        assert!(cache.load("mxc://a/wide", &path));

        let (cols, rows) = cache.cell_size("mxc://a/wide", 40).unwrap();
        assert_eq!(cols, 40);
        assert_eq!(rows, 10, "40 * 0.5 / 2");

        // Never wider than the pane, never taller than the cap.
        let (cols, _) = cache.cell_size("mxc://a/wide", 500).unwrap();
        assert_eq!(cols, MAX_COLS);
    }

    #[test]
    fn transmit_chunks_large_images_and_marks_only_the_last() {
        let png = vec![0u8; CHUNK * 2];
        let sequence = transmit(7, &png);
        assert!(sequence.contains("i=7"), "the image carries its id");
        // `m=1` marks a chunk that is not the last; both the first (which also
        // carries the parameters) and the continuation packets set it.
        assert_eq!(sequence.matches("m=1;").count(), 2, "all but the last");
        assert!(sequence.ends_with("\x1b\\"));
        // Transmitting only stores the image; the size belongs to the placement.
        assert!(
            !sequence.contains("c="),
            "columns and rows are a placement concern"
        );
    }

    /// A frame can be drawn twenty times a second, and each one used to delete
    /// every placement and put it straight back -- which makes the terminal
    /// recomposite a picture it is already showing. That recomposition is what
    /// reads as text tearing against an image.
    #[test]
    fn a_picture_that_has_not_moved_is_redrawn_nothing() {
        let mut cache = ImageCache::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.png");
        image::RgbImage::new(40, 40).save(&path).unwrap();
        assert!(cache.load("mxc://a/photo", &path));
        let geometry = Geometry {
            x: 1,
            y: 2,
            cols: 40,
            rows: 10,
            top_row: 0,
            rows_here: 10,
        };
        let first = cache.placement("mxc://a/photo", geometry).unwrap();
        assert!(first.transmit, "the first frame carries the bytes");

        // The next frame builds the same picture, but with nothing to upload.
        let second = cache.placement("mxc://a/photo", geometry).unwrap();
        assert!(!second.transmit, "the second frame sends nothing");
        assert!(second.data.is_empty());
        assert!(
            second.same_picture(&first),
            "the terminal is already showing it, so no write is needed"
        );
        assert!(
            unchanged(std::slice::from_ref(&first), std::slice::from_ref(&second)),
            "and the sets agree"
        );

        // Scrolling a row of the image out of the pane changes the crop, which
        // is a real change even though the image is the same one.
        let cropped = cache
            .placement(
                "mxc://a/photo",
                Geometry {
                    top_row: 1,
                    rows_here: 9,
                    ..geometry
                },
            )
            .unwrap();
        assert!(
            !cropped.same_picture(&second),
            "a different slice of the same picture is a different picture"
        );
        assert!(
            !unchanged(
                std::slice::from_ref(&second),
                std::slice::from_ref(&cropped)
            ),
            "so it must be written again"
        );

        // And so is a move: the cells it occupies changed.
        let moved = cache
            .placement("mxc://a/photo", Geometry { y: 3, ..geometry })
            .unwrap();
        assert!(!moved.same_picture(&second), "a move is a new picture");
    }

    /// Taking the pictures down is also a change: an empty set where one was is
    /// what a room switch or a scroll-out looks like, and skipping it would
    /// leave the old image hanging over the new room's text.
    #[test]
    fn an_empty_set_where_a_picture_was_is_still_a_change() {
        let mut cache = ImageCache::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.png");
        image::RgbImage::new(40, 40).save(&path).unwrap();
        assert!(cache.load("mxc://a/photo", &path));
        let shown = cache
            .placement(
                "mxc://a/photo",
                Geometry {
                    x: 0,
                    y: 0,
                    cols: 40,
                    rows: 10,
                    top_row: 0,
                    rows_here: 10,
                },
            )
            .unwrap();

        assert!(unchanged(&[], &[]), "nothing shown, nothing wanted");
        assert!(
            !unchanged(std::slice::from_ref(&shown), &[]),
            "a picture is on screen and none is wanted: the overlay must clear"
        );
        assert!(
            !unchanged(&[], std::slice::from_ref(&shown)),
            "and a picture is wanted where there is none"
        );
    }

    #[test]
    fn paint_deletes_placements_then_positions_each_image() {
        let mut out = Vec::new();
        paint(&mut out, &[]).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.starts_with("\x1b_Ga=d,d=a,q=2\x1b\\"),
            "delete the placements, keeping the pixel data"
        );

        let mut cache = ImageCache::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.png");
        image::RgbImage::new(40, 60).save(&path).unwrap();
        assert!(cache.load("mxc://a/photo", &path));

        let mut out = Vec::new();
        paint(
            &mut out,
            &[cache
                .placement(
                    "mxc://a/photo",
                    Geometry {
                        x: 3,
                        y: 4,
                        cols: 40,
                        rows: 10,
                        top_row: 0,
                        rows_here: 10,
                    },
                )
                .unwrap()],
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        // Row 4 and column 3 are the 0-based cell; kitty expects 1-based.
        assert!(text.contains("\x1b[5;4H"), "positions at y=4,x=3");
        assert!(
            text.contains("\x1b_Ga=p,i=1,c=40,r=10,x=0,y=0,w=40,h=60,C=1,z=-1,q=2\x1b\\"),
            "displays the stored image, whole since none of it is cropped"
        );
        assert!(
            text.contains("\x1b_Ga=t,f=100,i=1,q=2"),
            "the first frame sends it"
        );
    }

    /// An image that has scrolled partly out of the pane is cropped, not
    /// stretched: the rows that are still visible are drawn at the size the
    /// whole image would have had, and the rows above them are cut from the
    /// source instead of being squeezed away.
    #[test]
    fn a_partly_visible_image_is_cropped_not_stretched() {
        let mut cache = ImageCache::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tall.png");
        // 200x400 pixels: twice as tall as wide, so 24 rows at full width.
        image::RgbImage::new(200, 400).save(&path).unwrap();
        assert!(cache.load("mxc://a/tall", &path));
        let (_, full_rows) = cache.cell_size("mxc://a/tall", 40).unwrap();
        assert_eq!(full_rows, 24);

        // First frame: the bytes go out.
        let whole = cache
            .placement(
                "mxc://a/tall",
                Geometry {
                    x: 0,
                    y: 0,
                    cols: 40,
                    rows: full_rows,
                    top_row: 0,
                    rows_here: full_rows,
                },
            )
            .unwrap();
        assert!(whole.transmit, "the first frame sends the bytes");
        assert_eq!(whole.src_y, 0);

        // Six rows have scrolled out above the pane; twelve are still in it.
        let cropped = cache
            .placement(
                "mxc://a/tall",
                Geometry {
                    x: 0,
                    y: 0,
                    cols: 40,
                    rows: full_rows,
                    top_row: 6,
                    rows_here: 12,
                },
            )
            .unwrap();
        assert_eq!(cropped.rows, 12, "only the visible rows are drawn");
        assert_eq!(
            cropped.src_y, 100,
            "a quarter of the 400 pixels is cut off the top"
        );
        assert_eq!(
            cropped.src_height, 200,
            "half the picture is left, at full scale"
        );
        assert!(
            !cropped.transmit,
            "the bytes went out on the first frame, this one only moves"
        );
    }

    /// A redraw re-positions an image the terminal already holds: the second
    /// placement must carry no pixel data, which is what keeps a full-speed
    /// renderer from re-uploading every image on every frame.
    #[test]
    fn only_the_first_frame_of_an_image_carries_its_bytes() {
        let mut cache = ImageCache::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.png");
        image::RgbImage::new(40, 40).save(&path).unwrap();
        assert!(cache.load("mxc://a/photo", &path));

        let first = cache
            .placement(
                "mxc://a/photo",
                Geometry {
                    x: 0,
                    y: 0,
                    cols: 40,
                    rows: 10,
                    top_row: 0,
                    rows_here: 10,
                },
            )
            .unwrap();
        assert!(first.transmit, "the first placement sends the bytes");
        let second = cache
            .placement(
                "mxc://a/photo",
                Geometry {
                    x: 0,
                    y: 5,
                    cols: 40,
                    rows: 10,
                    top_row: 0,
                    rows_here: 10,
                },
            )
            .unwrap();
        assert!(!second.transmit, "the second one only moves it");
    }
}
