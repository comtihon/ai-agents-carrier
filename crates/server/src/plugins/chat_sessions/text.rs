use carrier_agents::conversations::{certain_len, redact_broken_off, redact_named};
use carrier_net::mask::masker;

/// More than this is not held back to find a secret that goes on and on. A
/// private key has a few KB.
const MAX_HELD: usize = 16 * 1024;
/// How many places to cut at are looked at. Nearly always the last but one
/// fits.
const CUTS: usize = 8;

/// Text that arrives in pieces, a piece per frame, redacted like every other
/// text of an agent.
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
        if let Some((cut, text)) = self.cut() {
            let (frame, _) = self.held.drain(..cut).next_back()?;
            return Some((frame, text));
        }
        // However long the first frame is, its end may be in the next one.
        let more: usize = self.held.iter().skip(1).map(|(_, text)| text.len()).sum();
        if more > MAX_HELD {
            return self.flush();
        }
        None
    }

    /// The rest; the text ends here.
    pub fn flush(&mut self) -> Option<(u64, String)> {
        let text = redacted(&self.held);
        let (frame, _) = self.held.drain(..).next_back()?;
        Some((frame, text))
    }

    /// The frames that can be let out, and their text.
    fn cut(&self) -> Option<(usize, String)> {
        let certain = certain(&self.held);
        if certain.is_empty() {
            return None;
        }
        let whole = redacted(&self.held);
        let cuts = (1..=self.held.len()).rev().take(CUTS);
        let texts = cuts.map(|cut| (cut, redacted(&self.held[..cut])));
        // The second condition: no secret lies across the cut, or its rest
        // would be let out as the beginning of the next text.
        texts.into_iter().find(|(cut, text)| {
            certain.starts_with(text)
                && whole.strip_prefix(text).is_some_and(|rest| rest == redacted(&self.held[*cut..]))
        })
    }
}

/// What the redacted text begins with, whatever follows.
fn certain(pieces: &[(u64, String)]) -> String {
    let mut stream = masker().stream();
    let text: String = pieces.iter().map(|(_, text)| stream.push(text)).collect();
    redact_named(&text[..certain_len(&text)])
}

fn redacted(pieces: &[(u64, String)]) -> String {
    let mut stream = masker().stream();
    let mut text: String = pieces.iter().map(|(_, text)| stream.push(text)).collect();
    text.push_str(&stream.finish());
    redact_broken_off(&text)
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
        for begin in ["x".to_owned(), format!("{}: \"x", "password")] {
            let mut text = Pieces::default();
            assert_eq!(text.push(1, &begin), None);
            assert_eq!(text.push(2, &"x".repeat(MAX_HELD + 1)).unwrap().0, 2);
            assert_eq!(text.flush(), None);
        }
    }

    /// Texts with something in them that only its name or place gives away.
    /// Put together here, so that secret scanners do not take them for real.
    fn named() -> Vec<(String, &'static str)> {
        let [begin, end] = ["BEGIN", "END"].map(|edge| format!("-----{edge} RSA PRIVATE KEY-----"));
        let value = "hunter2";
        let long = "abcdefgh1234";
        vec![
            (format!("Set {}={value} in .env", "API_TOKEN"), value),
            (format!("{} : {value}\nthen go on", "password"), value),
            (format!("{}:\n  {value}, and more", "my.secret-name"), value),
            (format!("curl -H '{}: {} {long}' x", "Authorization", "Bearer"), long),
            (format!("send {} {long} along", "basic"), long),
            (format!("run --{} {long} now", "api-key"), long),
            (format!("run --{}={long};ls", "api-key"), long),
            (format!("{}=\"two words {value}\" is it", "DB_PASSWD"), value),
            (format!("{}='{value}\nand {value}' is it", "credentials"), value),
            (format!("{}: {begin}\nMII{value}\n{end}\nso", "private_key"), value),
            (format!("see https://m/x?key={long}&z=1 there"), long),
            (format!("é {}={value} ü", "token"), value),
        ]
    }

    #[test]
    fn what_a_name_gives_away_is_masked_wherever_it_is_cut() {
        for (text, secret) in named() {
            let whole: String = told(&[&text]).into_iter().map(|(_, text)| text).collect();
            assert!(whole.contains("[REDACTED]") && !whole.contains(secret), "{whole}");
            let cuts: Vec<usize> = text.char_indices().map(|(at, _)| at).collect();
            for (n, first) in cuts.iter().enumerate() {
                for second in cuts[n..].iter().step_by(5) {
                    let pieces = [&text[..*first], &text[*first..*second], &text[*second..]];
                    let joined: String = told(&pieces).into_iter().map(|(_, text)| text).collect();
                    assert_eq!(joined, whole, "{pieces:?}");
                }
            }
            let letters: Vec<String> = text.chars().map(String::from).collect();
            let letters: Vec<&str> = letters.iter().map(String::as_str).collect();
            let joined: String = told(&letters).into_iter().map(|(_, text)| text).collect();
            assert_eq!(joined, whole);
            for stop in 1..letters.len() {
                let mut first = Pieces::default();
                let before: Vec<_> =
                    (1..).zip(&letters[..stop]).filter_map(|(frame, piece)| first.push(frame, piece)).collect();
                let seen = before.last().map_or(0, |(frame, _)| usize::try_from(*frame).unwrap());
                let after = told(&letters[seen..]);
                let joined: String = before.into_iter().chain(after).map(|(_, text)| text).collect();
                assert_eq!(joined, whole, "stopped after {stop}");
            }
        }
    }

    #[test]
    fn a_value_that_is_broken_off_is_masked() {
        for text in [format!("{}=\"two wo", "password"), format!("{}=hunt", "password")] {
            assert_eq!(told(&[&text]), [piece(1, "password=[REDACTED]")]);
        }
    }

    /// A word is held until it ends, and one that names a secret until it is
    /// clear that no value follows.
    #[test]
    fn prose_about_secrets_comes_soon() {
        let text = "The token is valid. Set \"password:\" in the file, it's a secret. A basic test; don't share it. ";
        let words: Vec<&str> = text.split_inclusive(' ').collect();
        let mut pieces = Pieces::default();
        let mut waited = 0;
        for (frame, word) in (1..).zip(&words) {
            let held = match pieces.push(frame, word) {
                Some((last, _)) => frame - last,
                None => pieces.held.len() as u64,
            };
            waited = waited.max(held);
        }
        assert!(waited <= 2, "{waited}");
        assert!(pieces.held.is_empty());
    }
}
