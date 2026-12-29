//! Where the canvas draws each step (`ui.nodes`).
//!
//! A layered layout, left to right: a step's layer is its longest path from a
//! root (edges that close a loop are ignored), its order within the layer
//! comes from a few barycentre sweeps, and its y coordinate is the closest
//! arrangement to its neighbours' average that keeps a clear gap. So a fan-out
//! is centred on its branches and a join on the branches arriving at it.
//! Unconnected parts are stacked.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use carrier_core::step::Step;
use carrier_core::{json, Object, Value};

use super::normalize::{declared_edges, normalized, Edge};

/// Size of a step node on the canvas.
const NODE: (f64, f64) = (176.0, 44.0);
const STEP: (f64, f64) = (280.0, 110.0);
const ORIGIN: (f64, f64) = (40.0, 40.0);

pub type Position = (i64, i64);
type Neighbours<'a> = HashMap<&'a str, Vec<&'a str>>;

struct Links<'a> {
    succ: Neighbours<'a>,
    pred: Neighbours<'a>,
}

impl<'a> Links<'a> {
    fn new(ids: &[&'a str], edges: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let empty = || ids.iter().map(|id| (*id, Vec::new())).collect::<Neighbours<'a>>();
        let mut links = Self { succ: empty(), pred: empty() };
        for (from, to) in edges {
            links.succ.entry(from).or_default().push(to);
            links.pred.entry(to).or_default().push(from);
        }
        links
    }

    fn after(&self, id: &str) -> &[&'a str] {
        self.succ.get(id).map_or(&[], Vec::as_slice)
    }

    fn before(&self, id: &str) -> &[&'a str] {
        self.pred.get(id).map_or(&[], Vec::as_slice)
    }
}

/// Weakly connected parts, each in step order.
fn components<'a>(ids: &[&'a str], links: &Links<'a>) -> Vec<Vec<&'a str>> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for start in ids {
        if !seen.insert(*start) {
            continue;
        }
        let mut stack = vec![*start];
        let mut group = HashSet::from([*start]);
        while let Some(id) = stack.pop() {
            for next in links.after(id).iter().chain(links.before(id)) {
                if seen.insert(next) {
                    group.insert(next);
                    stack.push(next);
                }
            }
        }
        out.push(ids.iter().copied().filter(|id| group.contains(id)).collect());
    }
    out
}

/// The edges of `group` that do not close a loop, by depth-first search from
/// its roots. An explicit stack: definitions may be long chains.
fn forward_edges<'a>(group: &[&'a str], links: &Links<'a>) -> BTreeSet<(&'a str, &'a str)> {
    let roots = group.iter().filter(|id| links.before(id).is_empty());
    let mut forward = BTreeSet::new();
    let (mut open, mut done) = (HashSet::new(), HashSet::new());
    // Nodes reachable only through a cut loop become roots of their own.
    for root in roots.chain(group) {
        if done.contains(root) {
            continue;
        }
        open.insert(*root);
        let mut stack = vec![(*root, 0)];
        while let Some((node, index)) = stack.last_mut() {
            let Some(next) = links.after(node).get(*index).copied() else {
                open.remove(node);
                done.insert(*node);
                stack.pop();
                continue;
            };
            *index += 1;
            if open.contains(next) {
                continue;
            }
            forward.insert((*node, next));
            if !done.contains(next) {
                open.insert(next);
                stack.push((next, 0));
            }
        }
    }
    forward
}

fn depths<'a>(group: &[&'a str], links: &Links<'a>) -> HashMap<&'a str, usize> {
    let mut missing: HashMap<&str, usize> = group.iter().map(|id| (*id, links.before(id).len())).collect();
    let mut depth: HashMap<&str, usize> = group.iter().map(|id| (*id, 0)).collect();
    let mut queue: VecDeque<&str> = group.iter().copied().filter(|id| links.before(id).is_empty()).collect();
    while let Some(id) = queue.pop_front() {
        let next_depth = depth.get(id).copied().unwrap_or_default() + 1;
        for next in links.after(id) {
            let d = depth.entry(next).or_default();
            *d = (*d).max(next_depth);
            let left = missing.entry(next).or_default();
            *left = left.saturating_sub(1);
            if *left == 0 {
                queue.push_back(next);
            }
        }
    }
    depth
}

fn mean(values: impl Iterator<Item = f64>) -> Option<f64> {
    let (sum, count) = values.fold((0.0, 0.0), |(s, n), v| (s + v, n + 1.0));
    (count > 0.0).then(|| sum / count)
}

/// Layer indices in sweep order: down on even sweeps, back up on odd ones.
fn sweep(layers: usize, round: usize) -> Vec<usize> {
    if round % 2 == 0 {
        (0..layers).collect()
    } else {
        (0..layers).rev().collect()
    }
}

/// Reorder each layer so that edges between adjacent layers cross less.
fn order_layers<'a>(layers: &mut [Vec<&'a str>], links: &Links<'a>) {
    for round in 0..4 {
        for key in sweep(layers.len(), round) {
            let mut rank = HashMap::new();
            for other in [key.checked_sub(1), Some(key + 1)].into_iter().flatten() {
                for (i, id) in layers.get(other).into_iter().flatten().enumerate() {
                    rank.insert(*id, i as f64);
                }
            }
            let mut keyed: Vec<(f64, &str)> = layers[key]
                .iter()
                .enumerate()
                .map(|(i, id)| {
                    let near = if round % 2 == 0 { links.before(id) } else { links.after(id) };
                    (mean(near.iter().filter_map(|n| rank.get(n).copied())).unwrap_or(i as f64), *id)
                })
                .collect();
            keyed.sort_by(|a, b| a.0.total_cmp(&b.0)); // stable: ties keep their order
            layers[key] = keyed.into_iter().map(|(_, id)| id).collect();
        }
    }
}

/// The least-squares arrangement closest to `desired` that keeps consecutive
/// entries `gap` apart (pool adjacent violators).
fn spread(desired: &[f64], gap: f64) -> Vec<f64> {
    let mut blocks: Vec<(f64, usize)> = Vec::new();
    for (i, want) in desired.iter().enumerate() {
        let mut block = (want - i as f64 * gap, 1);
        while let Some((value, weight)) = blocks.last().copied().filter(|(value, _)| *value > block.0) {
            blocks.pop();
            let total = weight + block.1;
            block = ((value * weight as f64 + block.0 * block.1 as f64) / total as f64, total);
        }
        blocks.push(block);
    }
    let flat = blocks.into_iter().flat_map(|(value, weight)| std::iter::repeat_n(value, weight));
    flat.enumerate().map(|(i, value)| value + i as f64 * gap).collect()
}

fn place_component<'a>(group: &[&'a str], links: &Links<'a>) -> Vec<(&'a str, f64, f64)> {
    let forward = Links::new(group, forward_edges(group, links));
    let depth = depths(group, &forward);
    let layer_count = depth.values().max().map_or(0, |d| d + 1);
    let mut layers: Vec<Vec<&str>> = vec![Vec::new(); layer_count];
    for id in group {
        layers[depth.get(id).copied().unwrap_or_default()].push(id);
    }
    order_layers(&mut layers, &forward);

    let mut y: HashMap<&str, f64> = HashMap::new();
    for layer in &layers {
        y.extend(layer.iter().enumerate().map(|(i, id)| (*id, i as f64 * STEP.1)));
    }
    let at = |y: &HashMap<&str, f64>, id: &str| y.get(id).copied().unwrap_or_default();
    for round in 0..6 {
        for key in sweep(layers.len(), round) {
            let layer = &layers[key];
            let desired: Vec<f64> = layer
                .iter()
                .map(|id| {
                    let near = if round % 2 == 0 { forward.before(id) } else { forward.after(id) };
                    mean(near.iter().map(|n| at(&y, n))).unwrap_or_else(|| at(&y, id))
                })
                .collect();
            y.extend(layer.iter().copied().zip(spread(&desired, STEP.1)));
        }
    }
    let top = y.values().copied().fold(f64::INFINITY, f64::min);
    let x = |id: &str| ORIGIN.0 + depth.get(id).copied().unwrap_or_default() as f64 * STEP.0;
    group.iter().map(|id| (*id, x(id), at(&y, id) - top)).collect()
}

/// Canvas coordinates of every step.
pub fn layout_positions(steps: &[Step]) -> BTreeMap<String, Position> {
    let steps = normalized(steps);
    let edges: BTreeSet<Edge> = declared_edges(&steps);
    let mut known = HashSet::new();
    let ids: Vec<&str> = steps.iter().map(|s| s.id.as_str()).filter(|id| !id.is_empty() && known.insert(*id)).collect();
    // A step looping onto itself has no bearing on where it stands.
    let links = Links::new(&ids, edges.iter().filter(|(a, b)| a != b).map(|(a, b)| (a.as_str(), b.as_str())));
    let mut positions = BTreeMap::new();
    let mut offset = ORIGIN.1;
    for group in components(&ids, &links) {
        let mut bottom = offset;
        for (id, x, y) in place_component(&group, &links) {
            let y = y + offset;
            bottom = bottom.max(y);
            positions.insert(id.to_owned(), (x.round() as i64, y.round() as i64));
        }
        offset = bottom + 2.0 * STEP.1;
    }
    positions
}

fn stored_position(value: &Value) -> Option<Position> {
    let number = |key: &str| value.get(key).and_then(Value::as_f64).map(|v| v.round() as i64);
    Some((number("x")?, number("y")?))
}

/// `wanted`, moved down until it overlaps nothing in `taken`.
fn free_slot(wanted: Position, taken: &[Position]) -> Position {
    let (x, mut y) = wanted;
    let overlaps =
        |y: i64| taken.iter().any(|(tx, ty)| ((tx - x).abs() as f64) < NODE.0 && ((ty - y).abs() as f64) < NODE.1);
    while overlaps(y) {
        y += STEP.1 as i64;
    }
    (x, y)
}

/// Give every step a position in `ui.nodes`. Positions somebody arranged are
/// kept unless `relayout`; those of steps that are gone are dropped.
pub fn apply_layout(ui: &mut Object, steps: &[Step], relayout: bool) {
    let computed = layout_positions(steps);
    let stored = ui.get("nodes").and_then(Value::as_object).filter(|_| !relayout);
    let kept: BTreeMap<&String, Position> =
        computed.keys().filter_map(|id| Some((id, stored?.get(id).and_then(stored_position)?))).collect();
    let taken: Vec<Position> = kept.values().copied().collect();
    let nodes: Object = computed
        .iter()
        .map(|(id, wanted)| {
            let (x, y) = kept.get(id).copied().unwrap_or_else(|| free_slot(*wanted, &taken));
            (id.clone(), json!({ "x": x, "y": y }))
        })
        .collect();
    if nodes.is_empty() {
        ui.shift_remove("nodes");
    } else {
        ui.insert("nodes".into(), Value::Object(nodes));
    }
}
