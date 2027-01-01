use std::fmt;

use serde::{Deserialize, Serialize};

use crate::once::OpId;
use crate::plan::Author;

/// A frame of one session. A later connection counts from 1 again, so the
/// connection comes first in the order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) struct FrameId {
    pub connection: u32,
    pub frame: u64,
}

/// What made an entry. It is part of the entry's id, `<pos>-<origin>`: the
/// position finds the page, the origin tells whether it is there already.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Origin<'a> {
    /// The n-th entry a frame inserts.
    Frame(FrameId, usize),
    /// Clients choose their ids apart from each other, so only the sender makes
    /// one unique.
    Operation(&'a Author, &'a OpId),
}

impl fmt::Display for Origin<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Frame(id, n) => write!(f, "f{}.{}.{n}", id.connection, id.frame),
            Self::Operation(_, op) => write!(f, "o{op}"),
        }
    }
}

pub(crate) fn pos_of(entry_id: &str) -> Option<u64> {
    entry_id.split_once('-')?.0.parse().ok().filter(|pos| *pos > 0)
}

pub(crate) fn origin_of(entry_id: &str) -> &str {
    entry_id.split_once('-').map_or("", |(_, origin)| origin)
}

/// The frame an entry comes from, and its place in it.
pub(crate) fn frame_of(entry_id: &str) -> Option<(FrameId, usize)> {
    let mut parts = origin_of(entry_id).strip_prefix('f')?.split('.');
    let connection = parts.next()?.parse().ok()?;
    let frame = parts.next()?.parse().ok()?;
    Some((FrameId { connection, frame }, parts.next()?.parse().ok()?))
}
