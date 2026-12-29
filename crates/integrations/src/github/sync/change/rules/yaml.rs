//! A YAML file as a list of its values, each with its place in the source.
//!
//! What parsers read differently (aliases, tags, merge keys, repeated keys) is
//! refused, so that GitHub cannot see another file than the rules do.

use granit_parser::{Event, Parser, ScalarStyle, Span};

/// A step from a node to one of its children.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Part {
    Key(String),
    Item(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Scalar,
    List,
    Map,
}

#[derive(Debug, Clone)]
pub(super) struct Node {
    pub path: Vec<Part>,
    pub kind: Kind,
    /// Of a scalar.
    pub value: String,
    pub style: ScalarStyle,
    pub span: Span,
    /// Where the key is, if this is a value of a mapping: line from 1, column
    /// from 0.
    pub key: Option<(usize, usize)>,
}

/// Something open: a list with the items so far, or a mapping.
enum Open {
    List(usize),
    Map { keys: Vec<String>, key: Option<(String, (usize, usize))> },
}

/// The value of an entry is complete.
fn next(open: &mut [Open]) {
    match open.last_mut() {
        Some(Open::List(at)) => *at += 1,
        Some(Open::Map { key, .. }) => *key = None,
        None => {}
    }
}

/// The nodes of `text` in order; the error has the line.
pub(super) fn nodes(text: &str) -> Result<Vec<Node>, (usize, String)> {
    let mut nodes = Vec::new();
    let mut open: Vec<Open> = Vec::new();
    let mut documents = 0;
    for event in Parser::new_from_str(text) {
        let (event, span) = event.map_err(|error| (error.marker().line(), "it is not valid YAML".to_owned()))?;
        let line = span.start.line();
        let refuse = |why: &str| Err((line, why.to_owned()));
        let (kind, value, style) = match event {
            Event::DocumentStart { version, .. } => {
                documents += 1;
                if documents > 1 || version.is_some() {
                    return refuse("it must be a single YAML document without directives");
                }
                continue;
            }
            Event::SequenceEnd { .. } | Event::MappingEnd { .. } => {
                open.pop();
                next(&mut open);
                continue;
            }
            Event::Scalar { anchor_id, ref tag, .. }
            | Event::SequenceStart { anchor_id, ref tag, .. }
            | Event::MappingStart { anchor_id, ref tag, .. }
                if anchor_id != 0 || tag.is_some() =>
            {
                return refuse("anchors and tags are not allowed");
            }
            Event::Scalar { value, style, .. } => (Kind::Scalar, value.into_owned(), style),
            Event::SequenceStart { .. } => (Kind::List, String::new(), ScalarStyle::plain()),
            Event::MappingStart { .. } => (Kind::Map, String::new(), ScalarStyle::plain()),
            Event::StreamStart { .. } | Event::StreamEnd { .. } | Event::DocumentEnd { .. } | Event::Comment { .. } => {
                continue;
            }
            _ => return refuse("aliases are not allowed"),
        };
        let mut place = None;
        match open.last_mut() {
            Some(Open::Map { keys, key: key @ None }) => {
                if kind != Kind::Scalar || value == "<<" {
                    return refuse("merge keys and keys that are not plain text are not allowed");
                }
                if keys.contains(&value) {
                    return refuse("a key is repeated");
                }
                keys.push(value.clone());
                *key = Some((value, (line, span.start.col())));
                continue;
            }
            Some(Open::Map { key, .. }) => place = key.as_ref().map(|(_, place)| *place),
            Some(Open::List(_)) | None => {}
        }
        let path = open.iter().filter_map(|open| match open {
            Open::List(at) => Some(Part::Item(*at)),
            Open::Map { key, .. } => key.as_ref().map(|(name, _)| Part::Key(name.clone())),
        });
        nodes.push(Node { path: path.collect(), kind, value, style, span, key: place });
        match kind {
            Kind::Scalar => next(&mut open),
            Kind::List => open.push(Open::List(0)),
            Kind::Map => open.push(Open::Map { keys: Vec::new(), key: None }),
        }
    }
    Ok(nodes)
}
