//! A screen source made of whole copies of the display through the CPU: the screen agent's
//! fallback on the secure desktop when Desktop Duplication is refused there (plan 6 task 7, see
//! `link::agent_side`). The platform gives the copies (`rmstsc_platform::capture::ScreenCopy`,
//! GDI on Windows); this compares each with the one before and reports the bands of rows that
//! changed, like a capture's dirty rectangles. There is no GPU picture and no pointer; an encoder
//! gets the pixels copied to memory. Slow, which is acceptable for a password prompt.

use std::time::{Duration, Instant};

use rmstsc_platform::capture::{CaptureError, FrameInfo, OutputInfo, Rect, ScreenCopy};

use crate::screen::{ScreenSource, SourceEvent};

/// The shortest time between two copies (about 10 a second at most).
pub const COPY_INTERVAL: Duration = Duration::from_millis(100);
/// Changed rows are reported in bands of this many rows.
const BAND: u32 = 32;

/// Whole copies of the display.
pub trait Grab {
    fn output(&self) -> OutputInfo;
    /// The whole display now: BGRA, `width * 4` bytes per row, top row first.
    fn grab(&mut self) -> Result<Vec<u8>, CaptureError>;
}

impl Grab for ScreenCopy {
    fn output(&self) -> OutputInfo {
        ScreenCopy::output(self).clone()
    }

    fn grab(&mut self) -> Result<Vec<u8>, CaptureError> {
        ScreenCopy::grab(self)
    }
}

/// A [`ScreenSource`] over copies.
pub struct CopySource<G> {
    grab: G,
    output: OutputInfo,
    picture: Option<Vec<u8>>,
    last: Option<Instant>,
}

impl CopySource<ScreenCopy> {
    /// Copies of the primary display of the calling thread's desktop.
    pub fn open() -> Result<Self, CaptureError> {
        Ok(Self::new(ScreenCopy::open()?))
    }
}

impl<G: Grab> CopySource<G> {
    pub fn new(grab: G) -> Self {
        let output = grab.output();
        Self { grab, output, picture: None, last: None }
    }

    fn row_bytes(&self) -> usize {
        self.output.width as usize * 4
    }

    /// The bands of rows in which `new` differs from `old`, merged where they touch.
    fn changed_bands(&self, old: &[u8], new: &[u8]) -> Vec<Rect> {
        let row = self.row_bytes();
        let mut bands: Vec<Rect> = Vec::new();
        let mut y = 0;
        while y < self.output.height {
            let rows = BAND.min(self.output.height - y);
            let range = y as usize * row..(y + rows) as usize * row;
            if old.get(range.clone()) != new.get(range) {
                match bands.last_mut() {
                    Some(last) if last.bottom() == y => last.height += rows,
                    _ => bands.push(Rect::new(0, y, self.output.width, rows)),
                }
            }
            y += rows;
        }
        bands
    }
}

impl<G: Grab> ScreenSource for CopySource<G> {
    fn output(&self) -> OutputInfo {
        self.output.clone()
    }

    fn next_event(&mut self, timeout: Duration) -> Result<SourceEvent, CaptureError> {
        if let Some(last) = self.last {
            let due = last + COPY_INTERVAL;
            let now = Instant::now();
            if now < due {
                std::thread::sleep(timeout.min(due - now));
                if Instant::now() < due {
                    return Ok(SourceEvent::NoChange);
                }
            }
        }
        self.last = Some(Instant::now());
        let new = match self.grab.grab() {
            Ok(new) => new,
            Err(error) if error.is_transient() => return Ok(SourceEvent::Unavailable(error)),
            Err(error) => return Err(error),
        };
        let expected = self.row_bytes() * self.output.height as usize;
        if new.len() != expected {
            return Err(CaptureError::Os { what: "a copy of the screen", code: 0, message: format!("{} bytes, not {expected}", new.len()) });
        }
        let dirty = match &self.picture {
            None => vec![Rect::new(0, 0, self.output.width, self.output.height)],
            Some(old) => self.changed_bands(old, &new),
        };
        self.picture = Some(new);
        if dirty.is_empty() {
            return Ok(SourceEvent::NoChange);
        }
        Ok(SourceEvent::Frame(FrameInfo { desktop_updated: true, dirty, ..FrameInfo::default() }))
    }

    fn has_image(&self) -> bool {
        self.picture.is_some()
    }

    fn copy_to_memory(&mut self, rects: &[Rect]) -> Result<Vec<Vec<u8>>, CaptureError> {
        let Some(picture) = &self.picture else {
            return Err(CaptureError::Os { what: "copy_to_memory", code: 0, message: "no picture copied yet".into() });
        };
        let row = self.row_bytes();
        Ok(rects
            .iter()
            .map(|r| {
                let r = r.clip(self.output.width, self.output.height);
                let mut out = Vec::with_capacity(r.width as usize * r.height as usize * 4);
                for y in r.y..r.bottom() {
                    let start = y as usize * row + r.x as usize * 4;
                    out.extend_from_slice(&picture[start..start + r.width as usize * 4]);
                }
                out
            })
            .collect())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::VecDeque;

    use rmstsc_platform::capture::Refusal;

    use super::*;

    struct Scripted(VecDeque<Result<Vec<u8>, CaptureError>>);

    impl Grab for Scripted {
        fn output(&self) -> OutputInfo {
            OutputInfo { name: "copy".into(), width: 4, height: 70, left: 0, top: 0, desktop: (0, 0, 4, 70) }
        }
        fn grab(&mut self) -> Result<Vec<u8>, CaptureError> {
            self.0.pop_front().unwrap()
        }
    }

    fn picture(changed_row: Option<usize>) -> Vec<u8> {
        let mut p = vec![7u8; 4 * 4 * 70];
        if let Some(row) = changed_row {
            p[row * 16] = 9;
        }
        p
    }

    #[test]
    fn copies_report_the_whole_picture_then_the_bands_that_changed() {
        let refused = CaptureError::Refused(Refusal { display_off: None, secure_desktop: Some(true) });
        let mut source = CopySource::new(Scripted(VecDeque::from([
            Ok(picture(None)),
            Ok(picture(None)),
            Ok(picture(Some(40))),
            Err(refused.clone()),
        ])));
        let long = Duration::from_millis(500);
        let Ok(SourceEvent::Frame(first)) = source.next_event(long) else { panic!("the first copy") };
        assert_eq!(first.dirty, vec![Rect::new(0, 0, 4, 70)], "the whole picture first");
        assert!(source.has_image());
        assert!(matches!(source.next_event(long), Ok(SourceEvent::NoChange)), "nothing changed");
        let Ok(SourceEvent::Frame(second)) = source.next_event(long) else { panic!("a change") };
        assert_eq!(second.dirty, vec![Rect::new(0, 32, 4, 32)], "the band of row 40");
        assert!(second.pointer_position.is_none() && second.pointer_shape.is_none(), "no pointer from copies");
        // Another desktop in front: reported as the refusal, so the agent follows it.
        assert!(matches!(source.next_event(long), Ok(SourceEvent::Unavailable(e)) if e == refused));
        // The last picture is kept.
        let copied = source.copy_to_memory(&[Rect::new(0, 40, 2, 1), Rect::new(3, 69, 5, 5)]).unwrap();
        assert_eq!(copied[0], vec![9, 7, 7, 7, 7, 7, 7, 7]);
        assert_eq!(copied[1].len(), 4, "clipped to the display");
    }

    #[test]
    fn copies_are_not_taken_more_often_than_the_interval() {
        let mut source = CopySource::new(Scripted(VecDeque::from([Ok(picture(None)), Ok(picture(Some(1)))])));
        assert!(matches!(source.next_event(Duration::ZERO), Ok(SourceEvent::Frame(_))));
        // Within the interval, with a short wait: no copy is taken.
        assert!(matches!(source.next_event(Duration::from_millis(1)), Ok(SourceEvent::NoChange)));
        assert!(matches!(source.next_event(COPY_INTERVAL * 2), Ok(SourceEvent::Frame(_))));
    }
}
