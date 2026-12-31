//! What a step costs in an embedded plan, compared with plain Rust (spec §7.6).
//!
//! Three programs take the same tape of measurements:
//!
//! - `embedded`: the rolling sum in an [`EmbeddedPlan`], as a program embeds it;
//! - `operator`: the same operator, called directly;
//! - `plain`: a function written by hand for this one purpose. It knows no
//!   keys, no reasons and no state to save.
//!
//! Every step is timed on its own. Two programs are compared at a time and take
//! turns in going first. The time to read the clock is part of each value and is
//! reported beside them.
//!
//! ```text
//! cargo bench -p perper-core --bench embedded_latency
//! ```
//!
//! `cargo test --all-targets` runs a short tape and checks only the results.

use std::error::Error;
use std::hint::black_box;
use std::time::Instant;

use perper_core::embedded::{CapacityRule, EmbeddedPlan, FixedBuf, SingleNode};
use perper_core::identity::{Digest, LogicalStreamId};
use perper_core::operator::{Emitted, Event, EventOperator, InputPort, Validity};
use perper_core::rolling_sum::RollingSum3;

#[path = "../tests/support/counting.rs"]
mod counting;
use counting::{measure, HeapUse};

type Tape = Vec<Event<i64, i64>>;

/// Steps before the measured ones, for the caches and the branch predictor.
const WARM_UP: usize = 20_000;

/// The limits for which exceeded steps are counted, in nanoseconds. An
/// application sets its own; these show the shape of the tail.
const DEADLINES: [u64; 3] = [1_000, 10_000, 100_000];

trait Program {
    fn step(&mut self, event: &Event<i64, i64>) -> Option<i64>;
}

type Output = FixedBuf<Emitted<i64, Validity<i64>>>;

struct Embedded(EmbeddedPlan<SingleNode<RollingSum3>>, Output);
struct Operator(RollingSum3, Output);
#[derive(Default)]
struct Plain([i64; 3], usize);

impl Program for Embedded {
    #[inline(never)]
    fn step(&mut self, event: &Event<i64, i64>) -> Option<i64> {
        self.1.clear();
        self.0.step_event(event, &mut self.1).ok()?;
        self.1.as_slice().first()?.value.valid()
    }
}

impl Program for Operator {
    #[inline(never)]
    fn step(&mut self, event: &Event<i64, i64>) -> Option<i64> {
        self.1.clear();
        self.0.on_event(event, &mut self.1).ok()?;
        self.1.as_slice().first()?.value.valid()
    }
}

impl Program for Plain {
    #[inline(never)]
    fn step(&mut self, event: &Event<i64, i64>) -> Option<i64> {
        let Self([a, b, c], filled) = self;
        (*a, *b, *c) = (*b, *c, event.value);
        *filled = (*filled + 1).min(3);
        if *filled < 3 {
            return None;
        }
        a.checked_add(*b)?.checked_add(*c)
    }
}

fn operator() -> RollingSum3 {
    let source = LogicalStreamId(Digest::from_bytes([1; 32]));
    RollingSum3::new("benchmark", source).expect("a window of three is valid")
}

fn embedded() -> Embedded {
    let plan = EmbeddedPlan::single(operator(), CapacityRule::Halt);
    Embedded(plan, FixedBuf::with_capacity(1))
}

fn direct() -> Operator {
    Operator(operator(), FixedBuf::with_capacity(1))
}

/// Deterministic measurements with gaps between the keys.
fn tape(steps: usize) -> Tape {
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut key = 0i64;
    (0..steps)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            key += 1 + (state >> 60) as i64 % 3;
            Event::new(InputPort(0), key, 0, (state >> 33) as i64 % 2_001 - 1_000)
        })
        .collect()
}

fn timed(program: &mut impl Program, event: &Event<i64, i64>) -> (u64, Option<i64>) {
    let event = black_box(event);
    let start = Instant::now();
    let result = black_box(program.step(event));
    (start.elapsed().as_nanos() as u64, result)
}

/// How often the kernel has taken the thread off its processor: because it
/// waited, and because its time was up.
fn context_switches() -> Option<(u64, u64)> {
    let status = std::fs::read_to_string("/proc/thread-self/status").ok()?;
    let value = |name: &str| {
        let line = status.lines().find_map(|line| line.strip_prefix(name))?;
        line.trim().parse().ok()
    };
    Some((
        value("voluntary_ctxt_switches:")?,
        value("nonvoluntary_ctxt_switches:")?,
    ))
}

fn quantiles(mut values: Vec<i64>) -> [i64; 5] {
    values.sort_unstable();
    let last = values.len() - 1;
    [0.5, 0.95, 0.99, 0.999, 1.0].map(|q| values[(last as f64 * q).round() as usize])
}

fn show(name: &str, values: Vec<i64>) {
    let [p50, p95, p99, p999, max] = quantiles(values);
    println!("  {name:<22} {p50:>7} {p95:>7} {p99:>7} {p999:>7} {max:>9}");
}

/// Times every step of two programs on one tape and compares them.
fn compare(names: [&str; 2], mut a: impl Program, mut b: impl Program, tape: &Tape) -> HeapUse {
    let measured = tape.len() - WARM_UP.min(tape.len() / 2);
    let warm_up = tape.len() - measured;
    let mut times: Vec<(u64, u64)> = Vec::with_capacity(measured);
    let mut run = |index: usize, event: &Event<i64, i64>| {
        let ((ours, x), (theirs, y));
        if index.is_multiple_of(2) {
            (ours, x) = timed(&mut a, event);
            (theirs, y) = timed(&mut b, event);
        } else {
            (theirs, y) = timed(&mut b, event);
            (ours, x) = timed(&mut a, event);
        }
        assert_eq!(x, y, "the programs differ at step {index}");
        assert_eq!(x.is_some(), index >= 2);
        (ours, theirs)
    };
    for (index, event) in tape[..warm_up].iter().enumerate() {
        run(index, event);
    }
    let before = context_switches();
    let ((), heap) = measure(|| {
        for (index, event) in tape.iter().enumerate().skip(warm_up) {
            times.push(run(index, event));
        }
    });
    let after = context_switches();

    let [ours, theirs] = names;
    println!("\n{ours} and {theirs}, {measured} steps each, ns:");
    println!(
        "  {:<22} {:>7} {:>7} {:>7} {:>7} {:>9}",
        "", "p50", "p95", "p99", "p99.9", "max"
    );
    show(ours, times.iter().map(|t| t.0 as i64).collect());
    show(theirs, times.iter().map(|t| t.1 as i64).collect());
    let difference = |t: &(u64, u64)| t.0 as i64 - t.1 as i64;
    show(
        "difference per step",
        times.iter().map(difference).collect(),
    );
    let mean = times.iter().map(difference).sum::<i64>() as f64 / measured as f64;
    println!("  mean difference: {mean:.1} ns");
    for limit in DEADLINES {
        let ours = times.iter().filter(|t| t.0 > limit).count();
        let theirs = times.iter().filter(|t| t.1 > limit).count();
        println!("  steps over {:>3} us: {ours} and {theirs}", limit / 1_000);
    }
    if let (Some(before), Some(after)) = (before, after) {
        println!(
            "  context switches: {} waiting, {} displaced",
            after.0 - before.0,
            after.1 - before.1
        );
    }
    println!(
        "  allocations / deallocations: {} / {}",
        heap.allocations, heap.deallocations
    );
    heap
}

/// The time per step over the whole tape, without a clock between the steps.
fn whole_tape(mut program: impl Program, tape: &Tape) -> (f64, i64) {
    let start = Instant::now();
    let mut total = 0i64;
    for event in black_box(tape) {
        total = total.wrapping_add(program.step(event).unwrap_or(0));
    }
    let nanoseconds = start.elapsed().as_nanos() as f64;
    (nanoseconds / tape.len() as f64, black_box(total))
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn main() -> Result<(), Box<dyn Error>> {
    // Cargo gives this argument to `cargo bench` only.
    let is_benchmark = std::env::args().any(|argument| argument == "--bench");
    let steps = if is_benchmark { 200_000 } else { 2_000 };
    let tape = tape(steps + if is_benchmark { WARM_UP } else { 0 });
    if cfg!(debug_assertions) {
        println!("not optimized: only the results and the allocations mean anything");
    }

    let clock: Vec<i64> = (0..steps)
        .map(|_| Instant::now().elapsed().as_nanos() as i64)
        .collect();
    println!("steps {steps}, reading the clock takes, ns:");
    show("clock", clock);

    let heaps = [
        compare(["embedded", "plain"], embedded(), Plain::default(), &tape),
        compare(["embedded", "operator"], embedded(), direct(), &tape),
    ];

    let rounds = if is_benchmark { 21 } else { 1 };
    let mut means: [Vec<f64>; 3] = Default::default();
    for _ in 0..rounds {
        let found = [
            whole_tape(embedded(), &tape),
            whole_tape(direct(), &tape),
            whole_tape(Plain::default(), &tape),
        ];
        assert!(found.iter().all(|(_, total)| *total == found[0].1));
        for (means, (mean, _)) in means.iter_mut().zip(found) {
            means.push(mean);
        }
    }
    let [ours, operator, plain] = means.map(median);
    println!(
        "\nthe three programs without the clock, mean per step, median of {rounds} rounds, ns:"
    );
    let rows = [
        ("embedded: the rolling sum in an EmbeddedPlan", ours),
        ("operator: the same operator, called directly", operator),
        ("plain:    a loop with a window, written by hand", plain),
    ];
    for (program, mean) in rows {
        println!("  {program:<48} {mean:>6.2}");
    }

    if heaps.iter().any(|heap| *heap != HeapUse::default()) {
        return Err(format!("the steps touched the heap: {heaps:?}").into());
    }
    Ok(())
}
