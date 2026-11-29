//! Client-side redraw policy for the sixel graphics backend.
//!
//! Sixel pixels live in terminal cells: writing text over a cell erases them, and
//! nothing erases them when an image goes away. So the client remembers which pieces
//! it drew and re-emits or retires them around each text blit:
//!
//! - a piece that is new or changed is emitted;
//! - a piece is emitted again when the blit is a full redraw or when this frame's text
//!   diff rewrites any cell inside its rectangle;
//! - a piece that disappeared or moved has its cells invalidated in the blit encoder, so
//!   the diff repaints exactly those cells with text (this also lands in the damage check
//!   above for pieces overlapping the vacated cells);
//! - no piece ever reaches the last screen row, because a sixel ending there makes the
//!   host scroll.
//!
//! Encoded sixel bytes are cached with the drawn piece so damage re-emits are cheap.

use std::io::Write as _;
use std::sync::Arc;

use crate::kitty_graphics::sixel::{self, SixelPiece, SixelPieceKey};
use crate::protocol::{render_ansi::BlitEncoder, FrameData};

#[derive(Debug, Clone)]
struct DrawnPiece {
    key: SixelPieceKey,
    /// Cell rows actually shown after keeping the last screen row free.
    rows: u16,
    /// Encoded sixel; `None` when the piece cannot be drawn (undecodable image).
    bytes: Option<Arc<[u8]>>,
}

impl DrawnPiece {
    fn same_as(&self, key: &SixelPieceKey, rows: u16) -> bool {
        self.key == *key && self.rows == rows
    }
}

#[derive(Debug, Default)]
pub(super) struct SixelPresenter {
    drawn: Vec<DrawnPiece>,
}

/// Output of [`SixelPresenter::plan`]: bytes to write after the text blit, and the
/// drawn set to commit once the write succeeded.
pub(super) struct SixelPlan {
    pub(super) bytes: Vec<u8>,
    next: Vec<DrawnPiece>,
}

/// Rows of `piece` that may be shown on a screen `screen_height` rows tall: its bottom
/// edge stays at least one row above the screen bottom.
pub(super) fn visible_rows(piece: &SixelPiece, screen_height: u16) -> u16 {
    let rect = piece.key.rect;
    let room = screen_height.saturating_sub(1).saturating_sub(rect.y);
    rect.height.min(room)
}

impl SixelPresenter {
    pub(super) fn has_drawn(&self) -> bool {
        !self.drawn.is_empty()
    }

    /// Forgets everything drawn; the next frame treats every piece as new.
    pub(super) fn reset(&mut self) {
        self.drawn.clear();
    }

    pub(super) fn commit(&mut self, plan: SixelPlan) {
        self.drawn = plan.next;
    }

    /// Pieces that fit the screen, with the rows each may show.
    pub(super) fn fit<'a>(
        pieces: &'a [SixelPiece],
        frame: &FrameData,
    ) -> Vec<(&'a SixelPiece, u16)> {
        pieces
            .iter()
            .filter_map(|piece| {
                let rows = visible_rows(piece, frame.height);
                (rows > 0 && piece.key.rect.x < frame.width).then_some((piece, rows))
            })
            .collect()
    }

    /// Call before encoding the text blit: pieces that disappeared or moved get their
    /// cells invalidated, so the upcoming diff repaints them with text.
    pub(super) fn retire_gone(&self, fitted: &[(&SixelPiece, u16)], blit: &mut BlitEncoder) {
        for gone in self
            .drawn
            .iter()
            .filter(|drawn| !fitted.iter().any(|(p, rows)| drawn.same_as(&p.key, *rows)))
        {
            let rect = gone.key.rect;
            blit.invalidate_rect(rect.x, rect.y, rect.width, gone.rows);
        }
    }

    /// Call after the blit was encoded (but before it is committed): `full` is the
    /// blit's full-redraw flag.
    pub(super) fn plan(
        &self,
        fitted: Vec<(&SixelPiece, u16)>,
        frame: &FrameData,
        blit: &BlitEncoder,
        full: bool,
    ) -> SixelPlan {
        let mut bytes = Vec::new();
        let mut next = Vec::with_capacity(fitted.len());
        for (piece, rows) in fitted {
            let previous = self
                .drawn
                .iter()
                .find(|drawn| drawn.same_as(&piece.key, rows));
            let rect = piece.key.rect;
            let emit = full
                || previous.is_none()
                || blit.rect_will_change(frame, rect.x, rect.y, rect.width, rows);
            let encoded = match previous {
                Some(previous) => previous.bytes.clone(),
                None => sixel::render(piece, rows).map(Arc::from),
            };
            if emit {
                if let Some(encoded) = &encoded {
                    let _ = write!(bytes, "\x1b[{};{}H", rect.y + 1, rect.x + 1);
                    bytes.extend_from_slice(encoded);
                }
            }
            next.push(DrawnPiece {
                key: piece.key,
                rows,
                bytes: encoded,
            });
        }
        SixelPlan { bytes, next }
    }
}
