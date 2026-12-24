//! What happens to a definition before it is stored or shown.

pub mod layout;
mod moved;
pub mod normalize;
mod prepare;
mod stored;
mod view;

pub use layout::{apply_layout, layout_positions, Position};
pub use normalize::{declared_edges, implicit_edges, normalize_edges, Edge, END_MARKER};
pub use prepare::{Definitions, Problem, Severity};
pub(crate) use stored::{change_stored, Written};
pub use view::{graph_view, GraphEdge, GraphNode, GraphView};
