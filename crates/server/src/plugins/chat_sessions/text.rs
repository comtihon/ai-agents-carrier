use carrier_net::mask::masker;

/// More than this is not held back to find a secret that goes on and on.
const MAX_HELD: usize = 64 * 1024;
/// How many places to cut at are looked at. Nearly always the last but one
/// fits.
const CUTS: usize = 8;

/// Text that arrives in pieces, a piece per frame, with its secrets masked.
///
/// What is let out always ends where a frame ends, and nothing of the frames up
/// to there is kept: a process that takes over gets only the frames after it,
/// and has to find the same text in them.
#[derive(Default)]
pub struct Pieces {
    held: Vec<(u64, String)>,
}

impl Pieces {
    /// Add the text of a frame. Returns what is certain by now, with the last
    /// frame it is from.
    pub fn push(&mut self, frame: u64, text: &str) -> Option<(u64, String)> {
        self.held.push((frame, text.to_owned()));
        if self.held.iter().map(|(_, text)| text.len()).sum::<usize>() > MAX_HELD {
            return self.flush();
        }
        // Whatever follows, masking all of it begins with this.
        let mut stream = masker().stream();
        let certain: String = self.held.iter().map(|(_, text)| stream.push(text)).collect();
        let cuts = (1..=self.held.len()).rev().take(CUTS);
        let (cut, text) = cuts.map(|cut| (cut, masked(&self.held[..cut]))).find(|(_, t)| certain.starts_with(t))?;
        let (frame, _) = self.held.drain(..cut).next_back()?;
        Some((frame, text))
    }

    /// The rest; the text ends here.
    pub fn flush(&mut self) -> Option<(u64, String)> {
        let text = masked(&self.held);
        let (frame, _) = self.held.drain(..).next_back()?;
        Some((frame, text))
    }
}

fn masked(pieces: &[(u64, String)]) -> String {
    let mut stream = masker().stream();
    let mut text: String = pieces.iter().map(|(_, text)| stream.push(text)).collect();
    text.push_str(&stream.finish());
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is let out for `pieces`, which are the frames 1, 2, …
    fn told(pieces: &[&str]) -> Vec<(u64, String)> {
        let mut text = Pieces::default();
        let mut told: Vec<_> = (1..).zip(pieces).filter_map(|(frame, piece)| text.push(frame, piece)).collect();
        told.extend(text.flush());
        told
    }

    fn piece(frame: u64, text: &str) -> (u64, String) {
        (frame, text.to_owned())
    }

    #[test]
    fn words_come_one_frame_late() {
        assert_eq!(
            told(&["Hello", " wor", "ld", " again"]),
            [piece(1, "Hello"), piece(3, " world"), piece(4, " again")]
        );
        assert_eq!(told(&["A line\n", "and "]), [piece(1, "A line\n"), piece(2, "and ")]);
    }

    #[test]
    fn a_secret_cut_by_frames_is_masked() {
        masker().add("correct-horse battery");
        let told = told(&["It is correct", "-horse", " batt", "ery", ", ok", "?"]);
        let text: String = told.iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(text, "It is ****, ok?");
        assert!(told[0].0 >= 4, "{told:?}");
    }

    /// Wherever a process stops, the next one goes on with the frames after the
    /// last it let out.
    #[test]
    fn a_later_process_finds_the_rest() {
        masker().add("correct-horse battery");
        let pieces = ["It", " is", " correct", "-horse", " battery", " and", " https://u:pw", "@host", " end"];
        let whole: String = told(&pieces).into_iter().map(|(_, text)| text).collect();
        for stop in 1..pieces.len() {
            let mut first = Pieces::default();
            let before: Vec<_> =
                (1..).zip(&pieces[..stop]).filter_map(|(frame, piece)| first.push(frame, piece)).collect();
            let seen = before.last().map_or(0, |(frame, _)| usize::try_from(*frame).unwrap());
            let after = told(&pieces[seen..]);
            let joined: String = before.into_iter().chain(after).map(|(_, text)| text).collect();
            assert_eq!(joined, whole, "stopped after {stop}");
        }
    }

    #[test]
    fn a_text_without_an_end_is_not_held_forever() {
        let mut text = Pieces::default();
        let long = "x".repeat(MAX_HELD + 1);
        assert_eq!(text.push(1, &long).unwrap().0, 1);
        assert_eq!(text.flush(), None);
    }
}
