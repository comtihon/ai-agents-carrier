//! Random workflows whose result does not depend on what happens to them.

use std::collections::{BTreeMap, BTreeSet};

use carrier_core::{json, Value};

use super::Random;

pub struct Plan {
    pub steps: Vec<Value>,
    /// Steps no parallel branch contains: only from these can a run start
    /// again without losing what the other branches produced.
    pub top: Vec<String>,
    pub rejected: BTreeSet<String>,
    pub broken: BTreeSet<String>,
}

#[derive(Clone, Default)]
struct Place {
    /// State key that counts the iterations of the loop around it.
    counter: Option<String>,
    parallel: bool,
    depth: u32,
}

struct Author<'r> {
    random: &'r mut Random,
    ids: u32,
    /// Last step first.
    steps: Vec<Value>,
    plan: Plan,
}

impl Plan {
    pub fn new(random: &mut Random) -> Self {
        let plan = Self { steps: vec![], top: vec![], rejected: BTreeSet::new(), broken: BTreeSet::new() };
        let mut author = Author { random, ids: 0, steps: Vec::new(), plan };
        author.sequence(&Place::default(), 2, 5, "END");
        let Author { mut steps, mut plan, .. } = author;
        steps.reverse();
        connect(&mut steps);
        plan.steps = steps;
        plan
    }
}

/// Tell each worker the step before it, whose output it must find in state.
fn connect(steps: &mut [Value]) {
    let mut before: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for step in steps.iter() {
        let routes = step["routes"].as_array().into_iter().flatten().map(|route| &route["next"]);
        let targets = step["targets"].as_array().into_iter().flatten();
        for next in routes.chain(targets).chain([&step["next"]]).filter_map(Value::as_str) {
            before.entry(next.into()).or_default().push(step["id"].as_str().unwrap().into());
        }
    }
    let workers: BTreeSet<String> = steps
        .iter()
        .filter(|s| s["type"] == "worker" && s.get("when").is_none())
        .map(|s| s["id"].as_str().unwrap().into())
        .collect();
    for step in steps.iter_mut().filter(|step| step["type"] == "worker") {
        if let Some([only]) = before.get(step["id"].as_str().unwrap()).map(Vec::as_slice) {
            if workers.contains(only) {
                step["after"] = only.clone().into();
            }
        }
    }
}

impl Author<'_> {
    fn id(&mut self, prefix: &str) -> String {
        self.ids += 1;
        format!("{prefix}{}", self.ids)
    }

    fn add(&mut self, place: &Place, id: &str, step: Value) -> String {
        let mut step = step;
        step["id"] = id.into();
        if !place.parallel {
            self.plan.top.push(id.into());
        }
        self.steps.push(step);
        id.into()
    }

    /// Steps that end at `next`; the id of the first one.
    fn sequence(&mut self, place: &Place, least: u64, most: u64, next: &str) -> String {
        let length = least + self.random.below(most - least + 1);
        (0..length).fold(next.to_owned(), |next, _| self.block(place, &next))
    }

    fn block(&mut self, place: &Place, next: &str) -> String {
        let nested = place.depth < 2;
        match self.random.below(12) {
            0 if nested => self.fan(place, next),
            1 if nested => self.fan(place, next),
            2 if nested && place.counter.is_none() => self.repeat(place, next),
            3 if nested => self.choice(place, next),
            4 => self.approval(place, next),
            5 => {
                let id = self.id("ask");
                self.add(
                    place,
                    &id,
                    json!({"type": "ask_context", "questions": ["Sure?"], "output_key": id, "next": next}),
                )
            }
            6 => {
                let id = self.id("child");
                self.add(place, &id, json!({"type": "workflow", "workflow_id": "child", "next": next}))
            }
            _ => self.worker(place, next),
        }
    }

    fn worker(&mut self, place: &Place, next: &str) -> String {
        let id = self.id("s");
        let mut step = json!({"type": "worker", "next": next});
        if let Some(counter) = &place.counter {
            step["iteration"] = counter.clone().into();
        }
        match self.random.below(8) {
            0 => {
                step["transient"] = 2.into();
                step["retry"] = json!({"max_attempts": 3, "initial_seconds": 0, "max_seconds": 0});
            }
            1 => step["looks"] = 3.into(),
            2 => step["when"] = "nothing".into(),
            3 => step["fails_softly"] = true.into(),
            4 => step["large"] = true.into(),
            5 => {
                step["breaks"] = true.into();
                self.plan.broken.insert(id.clone());
            }
            _ => {}
        }
        self.add(place, &id, step)
    }

    fn approval(&mut self, place: &Place, next: &str) -> String {
        let id = self.id("ok");
        let mut step = json!({"type": "human_approval", "output_key": id, "next": next});
        if !place.parallel && place.depth == 0 && self.random.below(5) == 0 {
            self.plan.rejected.insert(id.clone());
            step = json!({"type": "human_approval", "output_key": id,
                "routes": [{"when": id, "next": next}, {"next": "END"}]});
        }
        self.add(place, &id, step)
    }

    fn fan(&mut self, place: &Place, next: &str) -> String {
        let join = self.id("join");
        self.add(place, &join, json!({"type": "join", "next": next}));
        let inside = Place { parallel: true, depth: place.depth + 1, ..place.clone() };
        let branches = 2 + self.random.below(2);
        let targets: Vec<String> = (0..branches).map(|_| self.sequence(&inside, 1, 2, &join)).collect();
        let id = self.id("fan");
        self.add(place, &id, json!({"type": "parallel", "targets": targets}))
    }

    fn choice(&mut self, place: &Place, next: &str) -> String {
        let inside = Place { depth: place.depth + 1, ..place.clone() };
        let taken = self.sequence(&inside, 1, 2, next);
        let known = self.plan.top.len();
        let other = self.sequence(&inside, 1, 1, next);
        self.plan.top.truncate(known);
        let id = self.id("if");
        let routes = json!([{"when": "request != 'go'", "next": other}, {"next": taken}]);
        self.add(place, &id, json!({"type": "switch", "routes": routes}))
    }

    fn repeat(&mut self, place: &Place, next: &str) -> String {
        let (check, count, counter) = (self.id("again"), self.id("count"), self.id("n"));
        self.add(place, &check, json!({"type": "switch"}));
        let at = self.steps.len() - 1;
        self.add(place, &count, json!({"type": "worker", "counts": counter, "next": check}));
        let inside = Place { counter: Some(counter.clone()), depth: place.depth + 1, ..place.clone() };
        let first = self.sequence(&inside, 1, 2, &count);
        let times = 2 + self.random.below(2);
        let mut back = json!({"when": format!("{counter} < {times}"), "next": first});
        if self.random.below(3) == 0 {
            back["wait_seconds"] = 0.01.into();
        }
        self.steps[at]["routes"] = json!([back, {"next": next}]);
        first
    }
}
