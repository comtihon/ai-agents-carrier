//! Random workflows on two processes that die, lose their leases and are
//! interfered with at random moments. However often that happens, a run ends
//! as one that nothing happened to.
//!
//! A case is its seed. `CARRIER_CHAOS_SEED=17` runs one (and prints it),
//! `CARRIER_CHAOS_RUNS=5000` that many instead of the few of an ordinary test
//! run. With MongoDB, timing differs from run to run: repeat a seed.

mod driver;
pub mod faults;
mod plan;
mod worker;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use carrier_store::Store;

use crate::database::{on_mongo, Database};

/// SplitMix64: the same numbers for a seed in every version of everything.
pub struct Random(pub u64);

impl Random {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }

    pub fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit
    }
}

fn number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

/// Run many cases, each on a thread and a runtime of its own.
fn run_cases(few: u64, threads: usize, case: impl Fn(u64) -> Result<(), String> + Sync) {
    let seeds = match number("CARRIER_CHAOS_SEED") {
        Some(seed) => seed..seed + 1,
        None => 0..number("CARRIER_CHAOS_RUNS").unwrap_or(few),
    };
    let next = AtomicU64::new(seeds.start);
    let failures = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| loop {
                let seed = next.fetch_add(1, Ordering::SeqCst);
                if seed >= seeds.end {
                    return;
                }
                if let Err(failure) = case(seed) {
                    failures.lock().unwrap().push(format!("seed {seed}: {failure}"));
                }
            });
        }
    });
    let failures = failures.into_inner().unwrap();
    let shown = failures.iter().take(10).map(String::as_str).collect::<Vec<_>>().join("\n\n");
    assert!(failures.is_empty(), "{} of {} cases failed\n{shown}", failures.len(), seeds.end - seeds.start);
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

#[test]
fn runs_end_as_if_nothing_had_happened() {
    let threads = std::thread::available_parallelism().map_or(4, usize::from);
    run_cases(60, threads, |seed| runtime().block_on(driver::check(seed, Database::Memory(Store::memory()))));
}

#[test]
fn runs_in_mongodb_end_as_if_nothing_had_happened() {
    run_cases(12, 6, |seed| {
        let outcome = Mutex::new(Ok(()));
        runtime().block_on(on_mongo(|database| async {
            *outcome.lock().unwrap() = driver::check(seed, database).await;
        }));
        outcome.into_inner().unwrap()
    });
}
