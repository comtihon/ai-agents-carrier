//! The log of a job: read with a bound, and cut to what explains a failure.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::LazyLock;
use std::time::Duration;

use carrier_core::{json, Error, Value};
use carrier_net::mask::{mask_text, REDACTED};
use chrono::DateTime;
use futures::StreamExt;
use regex::Regex;
use reqwest::Method;

use super::shown;
use crate::github::api::{Installation, Repo};
use crate::shared::http::{ApiError, ApiResult};

/// Of one log: what is downloaded at most, and what of it is held.
const MAX_DOWNLOAD: usize = 64 << 20;
const MAX_HELD: usize = 8 << 20;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(20);
/// What is held of a line in bytes, and shown of it in characters.
const MAX_LINE: usize = 4096;
const SHOWN_LINE: usize = 500;
/// How GitHub marks an error in a log.
const ERROR: &str = "##[error]";
/// Lines shown behind the error a step ended with.
const AFTER_ERROR: usize = 2;
const OTHER_ERRORS: usize = 10;

static ESCAPES: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)?|[^\[\]])|[\x00-\x08\x0b-\x1a\x1c-\x1f\x7f]")
        .ok()
});

struct Line {
    /// Seconds since 1970; 0 before the first timestamp.
    at: i64,
    text: String,
}

/// What is held of a log.
#[derive(Default)]
pub(super) struct Log {
    lines: VecDeque<Line>,
    /// Lines in front of the held ones.
    before: usize,
    total: usize,
    /// The log goes on behind what was downloaded.
    is_cut_off: bool,
    held: usize,
    in_key: bool,
}

impl Installation {
    /// The log of a finished job. With `wanted` only these lines are held, else
    /// the end.
    pub(super) async fn job_log(&self, repo: &Repo, job: u64, wanted: Option<Range<usize>>) -> ApiResult<Log> {
        let path = format!("/repos/{}/actions/jobs/{job}/logs", repo.as_str());
        let rest = self.tokens.rest();
        let address = rest.redirect(&path, &self.token().await?, "reading the job's log").await?;
        // Another host, and a signed address: it must not get the App's token.
        let request = rest.http.request(Method::GET, address.as_str()).header("User-Agent", "carrier");
        let response = rest.http.send(request.timeout(DOWNLOAD_TIMEOUT)).await?;
        match response.status().as_u16() {
            200..=299 => {}
            status @ (404 | 410) => return Err(ApiError::refused(status, "the log is gone".into())),
            status => return Err(Error::Upstream(format!("GitHub's storage of logs answered HTTP {status}")).into()),
        }
        let mut log = Log::default();
        let mut line = Vec::new();
        let mut size = 0;
        let mut chunks = response.bytes_stream();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk.map_err(|_| Error::Unavailable("the download of the log broke off".into()))?;
            for (at, part) in chunk.split(|byte| *byte == b'\n').enumerate() {
                if at > 0 {
                    log.push(&std::mem::take(&mut line), wanted.as_ref());
                }
                line.extend_from_slice(&part[..part.len().min(MAX_LINE.saturating_sub(line.len()))]);
            }
            size += chunk.len();
            if size > MAX_DOWNLOAD {
                log.is_cut_off = true;
                break;
            }
        }
        if !line.is_empty() {
            log.push(&line, wanted.as_ref());
        }
        Ok(log)
    }
}

/// The line without its timestamp, colours and what a progress bar overwrote.
fn clean(line: &str) -> (Option<i64>, String) {
    let line = line.trim_start_matches('\u{feff}');
    let stamped = line.split_once(' ').filter(|(at, _)| at.len() >= 20 && at.ends_with('Z'));
    let stamped = stamped.and_then(|(at, rest)| Some((DateTime::parse_from_rfc3339(at).ok()?.timestamp(), rest)));
    let (at, rest) = stamped.map_or((None, line), |(at, rest)| (Some(at), rest));
    let rest = rest.trim_end().rsplit('\r').next().unwrap_or_default();
    let text = ESCAPES.as_ref().map_or_else(|| rest.into(), |escapes| escapes.replace_all(rest, ""));
    (at, text.into_owned())
}

impl Log {
    fn push(&mut self, line: &[u8], wanted: Option<&Range<usize>>) {
        let (at, text) = clean(&String::from_utf8_lossy(line));
        let text = self.without_key(text);
        self.total += 1;
        if let Some(wanted) = wanted {
            if self.total < wanted.start {
                self.before = self.total;
            }
            if !wanted.contains(&self.total) {
                return;
            }
        }
        let at = at.or_else(|| self.lines.back().map(|line| line.at)).unwrap_or_default();
        self.held += text.len() + size_of::<Line>();
        self.lines.push_back(Line { at, text });
        while self.held > MAX_HELD {
            let Some(line) = self.lines.pop_front() else { break };
            self.held -= line.text.len() + size_of::<Line>();
            self.before += 1;
        }
    }

    /// Masking knows a private key by its first and its last line, which may
    /// not be shown together.
    fn without_key(&mut self, text: String) -> String {
        let is_end = text.contains("-----END ");
        if self.in_key {
            let is_body = !text.trim().contains(' ') || text.starts_with("Proc-Type:") || text.starts_with("DEK-Info:");
            self.in_key = is_body && !is_end;
            if is_body || is_end {
                return REDACTED.into();
            }
        }
        match text.find("-----BEGIN ") {
            Some(at) if text[at..].contains("PRIVATE KEY-----") && !is_end => {
                self.in_key = true;
                format!("{}{REDACTED}", &text[..at])
            }
            _ => text,
        }
    }

    /// The held lines, as many as fit into `room` characters.
    pub fn page(&self, room: usize) -> Value {
        if self.lines.is_empty() {
            return json!(format!("the log has only {} lines", self.total));
        }
        self.view(0..self.lines.len(), room, false)
    }

    /// At most `count` lines up to the error that ended the step which ran in
    /// `step` (seconds since 1970), or the end of the log without one.
    pub fn failure(&self, step: Option<(i64, i64)>, count: usize, room: usize) -> Value {
        if self.lines.is_empty() {
            return json!("the log is empty");
        }
        let is_in = |line: &Line| step.is_none_or(|(start, end)| (start..=end).contains(&line.at));
        let first = self.lines.iter().position(is_in);
        let last = self.lines.iter().rposition(is_in);
        let (first, last) = first.zip(last).unwrap_or((0, self.lines.len() - 1));
        let errors = || self.lines.iter().enumerate().filter(|(_, line)| line.text.contains(ERROR)).map(|(at, _)| at);
        let error = errors().rfind(|at| (first..=last).contains(at));
        let end = error.map_or(last, |at| last.min(at + AFTER_ERROR)) + 1;
        let range = first.max(end.saturating_sub(count))..end;
        let mut view = self.view(range.clone(), room, true);
        let others = errors().filter(|at| !range.contains(at)).take(OTHER_ERRORS);
        let others = others.map(|at| format!("{}: {}", self.before + at + 1, shown(&self.lines[at].text, 300)));
        let others: Vec<String> = others.collect();
        if !others.is_empty() {
            view["other_errors_by_line"] = json!(others);
        }
        view
    }

    /// Lines of `range`, from its end when `from_end`, until `room` is used up.
    fn view(&self, range: Range<usize>, room: usize, from_end: bool) -> Value {
        let text: Vec<&str> = self.lines.range(range.clone()).map(|line| line.text.as_str()).collect();
        // Together, for secrets of several lines.
        let masked = mask_text(&text.join("\n"));
        let mut lines: Vec<String> = masked.split('\n').map(|line| shown(line, SHOWN_LINE)).collect();
        if from_end {
            lines.reverse();
        }
        let mut used = 0;
        let fits = |line: &&String| {
            used += line.chars().count() + 1;
            used <= room.max(SHOWN_LINE * 2)
        };
        let count = lines.iter().take_while(fits).count();
        lines.truncate(count);
        if from_end {
            lines.reverse();
        }
        let start = if from_end { range.end.saturating_sub(count) } else { range.start };
        let (from, to) = (self.before + start + 1, self.before + start + count);
        let mut view = json!({"lines": format!("{from}-{to}"), "of": self.total, "text": lines.join("\n")});
        if from > 1 || to < self.total {
            view["left_out"] = json!("the other lines: name the check and give from_line (and lines) to see them");
        }
        if self.is_cut_off {
            view["incomplete"] =
                json!(format!("the log is longer than {} MiB; its end was not read", MAX_DOWNLOAD >> 20));
        }
        view
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(lines: &[&str]) -> Log {
        let mut log = Log::default();
        lines.iter().for_each(|line| log.push(line.as_bytes(), None));
        log
    }

    #[test]
    fn timestamps_colours_and_overwritten_text_are_removed() {
        for (line, text) in [
            ("\u{feff}2026-12-28T10:00:00.1234567Z \u{1b}[31mred\u{1b}[0m x", "red x"),
            ("2026-12-28T10:00:00.1234567Z 10%\r50%\rdone\r", "done"),
            ("\u{1b}]8;;https://x.example\u{7}link\u{1b}]8;;\u{7}", "link"),
            ("no stamp here", "no stamp here"),
            ("2026-12-28T10:00:00Z", "2026-12-28T10:00:00Z"),
        ] {
            assert_eq!(clean(line).1, text, "{line:?}");
        }
    }

    #[test]
    fn a_private_key_is_masked_also_when_only_its_middle_is_shown() {
        let [begin, end] = ["BEGIN", "END"].map(|edge| format!("-----{edge} RSA PRIVATE KEY-----"));
        let log = log(&["a", &format!("key: {begin}"), "MIIabc", "def=", &end, "b", &format!("{begin} is how"), "c d"]);
        let text: Vec<&str> = log.lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(text, ["a", "key: [REDACTED]", REDACTED, REDACTED, REDACTED, "b", REDACTED, "c d"]);
    }

    #[test]
    fn only_the_end_of_a_very_long_log_is_held() {
        let mut log = Log::default();
        let long = "x".repeat(MAX_LINE);
        (0..3000).for_each(|_| log.push(long.as_bytes(), None));
        assert!(log.held <= MAX_HELD && log.before > 0);
        assert_eq!((log.total, log.before + log.lines.len()), (3000, 3000));
        assert_eq!(log.failure(None, 1, 1000)["lines"], "3000-3000");
    }
}
