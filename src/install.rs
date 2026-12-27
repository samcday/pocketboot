//! Follows an image flashed over fastboot, so the UI can show an install screen.

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Phase {
    Receiving,
    Writing,
    /// The image isn't written up to its end. The host may have more to send,
    /// or the rest may be empty: the pieces don't say which one is the last.
    Waiting,
    Done,
    Failed(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Status {
    pub(crate) phase: Phase,
    /// Empty until the host names the partition.
    pub(crate) target: String,
    pub(crate) permille: u16,
}

/// The bytes of the whole image that one download holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Piece {
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) total: u64,
}

pub(crate) struct Tracker {
    report: Box<dyn Fn(Status) + Send>,
    status: Option<Status>,
    received: u64,
}

impl Tracker {
    pub(crate) fn new(report: impl Fn(Status) + Send + 'static) -> Self {
        Self {
            report: Box::new(report),
            status: None,
            received: 0,
        }
    }

    pub(crate) fn download_started(&mut self) {
        self.received = 0;
    }

    /// Receiving counts for half of a piece, writing for the other half.
    pub(crate) fn receiving(&mut self, start: u64, total: u64, received: u64) {
        self.received = received;
        let target = match self.status.take() {
            Some(Status {
                phase: Phase::Receiving | Phase::Waiting,
                target,
                ..
            }) => target,
            _ => String::new(),
        };
        self.set(
            Phase::Receiving,
            target,
            permille(start + received / 2, total),
        );
    }

    pub(crate) fn writing(&mut self, target: &str, piece: Piece, position: u64) {
        let size = piece.end.saturating_sub(piece.start);
        let first = permille(piece.start + (self.received / 2).min(size), piece.total);
        let last = permille(piece.end, piece.total);
        let written = permille(position.saturating_sub(piece.start), size);
        let done = u32::from(last - first) * u32::from(written) / 1000;
        self.set(Phase::Writing, target.to_string(), first + done as u16);
    }

    pub(crate) fn written(&mut self, target: &str, piece: Piece) {
        let phase = if piece.end >= piece.total {
            Phase::Done
        } else {
            Phase::Waiting
        };
        self.set(phase, target.to_string(), permille(piece.end, piece.total));
    }

    pub(crate) fn failed(&mut self, target: &str, error: impl ToString) {
        let permille = self.status.as_ref().map_or(0, |status| status.permille);
        self.set(
            Phase::Failed(error.to_string()),
            target.to_string(),
            permille,
        );
    }

    /// Between two pieces, the install may in fact be finished.
    pub(crate) fn disconnected(&mut self) {
        if let Some(Status {
            phase: Phase::Receiving,
            ..
        }) = &self.status
        {
            self.interrupted("The phone was disconnected");
        }
    }

    /// A download failed. Only matters if it was part of an install.
    pub(crate) fn interrupted(&mut self, error: impl ToString) {
        if let Some(Status {
            phase: Phase::Receiving | Phase::Waiting,
            target,
            ..
        }) = &self.status
        {
            let target = target.clone();
            self.failed(&target, error);
        }
    }

    fn set(&mut self, phase: Phase, target: String, permille: u16) {
        let status = Status {
            phase,
            target,
            permille,
        };
        (self.report)(status.clone());
        self.status = Some(status);
    }
}

fn permille(part: u64, total: u64) -> u16 {
    if total == 0 {
        return 1000;
    }
    (u128::from(part.min(total)) * 1000 / u128::from(total)) as u16
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    fn tracker() -> (Tracker, mpsc::Receiver<Status>) {
        let (tx, rx) = mpsc::channel();
        (Tracker::new(move |status| tx.send(status).unwrap()), rx)
    }

    fn last(rx: &mpsc::Receiver<Status>) -> Status {
        rx.try_iter().last().unwrap()
    }

    #[test]
    fn progress_covers_the_whole_image() {
        let (mut tracker, rx) = tracker();
        for piece in [
            Piece {
                start: 0,
                end: 400,
                total: 1000,
            },
            Piece {
                start: 400,
                end: 1000,
                total: 1000,
            },
        ] {
            let size = piece.end - piece.start;
            tracker.download_started();
            tracker.receiving(piece.start, piece.total, 0);
            tracker.receiving(piece.start, piece.total, size);
            tracker.writing("userdata", piece, piece.start);
            tracker.writing("userdata", piece, piece.start + size / 2);
            tracker.written("userdata", piece);
        }

        let statuses = rx.try_iter().collect::<Vec<_>>();
        let permille = statuses.iter().map(|s| s.permille).collect::<Vec<_>>();
        assert_eq!(permille, [0, 200, 200, 300, 400, 400, 700, 700, 850, 1000]);
        assert_eq!(statuses[4].phase, Phase::Waiting);
        assert_eq!(statuses[5].target, "userdata");
        assert_eq!(statuses[9].phase, Phase::Done);
    }

    #[test]
    fn raw_image_progress_starts_at_zero() {
        let (mut tracker, rx) = tracker();
        let piece = Piece {
            start: 0,
            end: 100,
            total: 100,
        };
        tracker.download_started();
        tracker.writing("boot", piece, 0);
        assert_eq!(last(&rx).permille, 0);
        tracker.writing("boot", piece, 50);
        assert_eq!(last(&rx).permille, 500);
    }

    #[test]
    fn disconnecting_fails_only_an_unfinished_download() {
        let (mut tracker, rx) = tracker();
        tracker.disconnected();
        assert!(rx.try_recv().is_err());

        tracker.receiving(0, 100, 10);
        tracker.disconnected();
        assert!(matches!(last(&rx).phase, Phase::Failed(_)));

        let skips_the_end = Piece {
            start: 0,
            end: 50,
            total: 100,
        };
        tracker.written("userdata", skips_the_end);
        tracker.disconnected();
        assert_eq!(last(&rx).phase, Phase::Waiting);

        let piece = Piece {
            start: 0,
            end: 100,
            total: 100,
        };
        tracker.written("userdata", piece);
        tracker.disconnected();
        assert_eq!(last(&rx).phase, Phase::Done);
    }
}
