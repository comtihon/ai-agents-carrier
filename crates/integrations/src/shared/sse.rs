//! Server-sent events, read.

/// Splits server-sent events into the data of each.
#[derive(Default)]
pub struct EventStream {
    pending: Vec<u8>,
    data: Vec<String>,
}

impl EventStream {
    /// The events that are complete with `chunk`.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<String> {
        let searched = self.pending.len();
        self.pending.extend_from_slice(chunk);
        let mut events = Vec::new();
        let mut start = 0;
        let mut from = searched;
        while let Some(end) = self.pending[from..].iter().position(|b| *b == b'\n').map(|i| from + i) {
            let line = String::from_utf8_lossy(&self.pending[start..end]);
            let line = line.trim_end_matches('\r');
            if line.is_empty() {
                if !self.data.is_empty() {
                    events.push(self.data.join("\n"));
                    self.data.clear();
                }
            } else if let Some(data) = line.strip_prefix("data:") {
                self.data.push(data.strip_prefix(' ').unwrap_or(data).to_owned());
            }
            start = end + 1;
            from = start;
        }
        self.pending.drain(..start);
        events
    }

    /// Bytes held of an event that is not complete.
    pub fn pending(&self) -> usize {
        self.pending.len() + self.data.iter().map(String::len).sum::<usize>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_arrive_in_any_pieces() {
        let text = b": hi\r\nevent: message\r\ndata: {\"a\":\r\ndata: 1}\r\n\r\nid: 3\ndata:x\n\n\n\ndata: unfinished";
        for size in [1, 2, 7, text.len()] {
            let mut stream = EventStream::default();
            let events: Vec<_> = text.chunks(size).flat_map(|chunk| stream.feed(chunk)).collect();
            assert_eq!(events, ["{\"a\":\n1}", "x"], "{size}");
        }
    }
}
