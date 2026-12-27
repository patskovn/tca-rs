//! A log of how long each frame took to make, for finding out where the
//! time goes and whether frames are late.
//!
//! It is off unless the application is started with `FRAME_LOG` set to
//! the file to write to. Each frame the window draws is one line:
//!
//! ```text
//! at_ms  gap_ms  frame_ms  rows  rows_ms
//! ```
//!
//! - `at_ms`: when the frame was begun, since the first.
//! - `gap_ms`: how long since the frame before was begun. A display asks
//!   for a frame every 16.7 ms at 60 Hz, so a gap of twice that in the
//!   middle of a scroll is a frame that was missed.
//! - `frame_ms`: from the window's view beginning to render until the
//!   frame was laid out, painted and handed to the GPU. Over 16.7 ms and
//!   the frame was late.
//! - `rows`: how many rows of the long list were made for it.
//! - `rows_ms`: how much of `frame_ms` went on making those rows' elements.
//!   Laying them out, wrapping their text among it, is in `frame_ms` and
//!   not in this.
//!
//! What it cannot see is what the GPU and the display do with the frame
//! after it is handed over.

use std::cell::RefCell;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::time::{Duration, Instant};

use gpui::App;

struct Log {
    to: BufWriter<File>,
    first: Instant,
    /// When the frame before this one was begun.
    before: Option<Instant>,
    /// The frame being made, if one is.
    frame: Option<Frame>,
}

struct Frame {
    begun: Instant,
    rows: usize,
    on_rows: Duration,
}

thread_local! {
    static LOG: RefCell<Option<Log>> = RefCell::new(open());
}

fn open() -> Option<Log> {
    let path = std::env::var_os("FRAME_LOG")?;
    let mut to = BufWriter::new(File::create(path).ok()?);
    writeln!(to, "at_ms\tgap_ms\tframe_ms\trows\trows_ms").ok()?;
    Some(Log {
        to,
        first: Instant::now(),
        before: None,
        frame: None,
    })
}

/// Says a frame has begun. The window's view calls it as it begins to
/// render, which it does first in every frame.
pub fn begun(cx: &mut App) {
    let logging = LOG.with_borrow_mut(|log| {
        let Some(log) = log else { return false };
        // Rendered a second time in the one frame.
        if log.frame.is_some() {
            return false;
        }
        log.frame = Some(Frame {
            begun: Instant::now(),
            rows: 0,
            on_rows: Duration::ZERO,
        });
        true
    });
    if logging {
        // Run once the window is done with the frame.
        cx.defer(|_| done());
    }
}

fn done() {
    LOG.with_borrow_mut(|log| {
        let Some(log) = log else { return };
        let Some(frame) = log.frame.take() else {
            return;
        };
        let ms = |time: Duration| time.as_secs_f64() * 1000.;
        let gap = log
            .before
            .map_or(0., |before| ms(frame.begun.duration_since(before)));
        log.before = Some(frame.begun);
        let _ = writeln!(
            log.to,
            "{:.1}\t{:.1}\t{:.2}\t{}\t{:.2}",
            ms(frame.begun.duration_since(log.first)),
            gap,
            ms(frame.begun.elapsed()),
            frame.rows,
            ms(frame.on_rows),
        );
        // A line is of no use in a buffer if the application is stopped.
        let _ = log.to.flush();
    });
}

/// Times the making of one row of the long list: from this until what it
/// returns is dropped.
pub fn row() -> Option<Row> {
    LOG.with_borrow(|log| log.as_ref().and_then(|log| log.frame.as_ref()).is_some())
        .then(|| Row(Instant::now()))
}

pub struct Row(Instant);

impl Drop for Row {
    fn drop(&mut self) {
        LOG.with_borrow_mut(|log| {
            if let Some(frame) = log.as_mut().and_then(|log| log.frame.as_mut()) {
                frame.rows += 1;
                frame.on_rows += self.0.elapsed();
            }
        });
    }
}
