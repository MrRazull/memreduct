//! Deterministic tray replay for scripts/bench-rust-tray.ps1.
//! No window, Shell, native memory query, cleanup or real clock scheduling.
use memreduct_core::g2_icon::{IconKey, IconToken, TooltipLabels, TrayChange, TrayPresenter, TraySink};
use memreduct_core::g2_timer::{CycleKind, SnapshotKind, TimerCycle, TimerMode};
use memreduct_core::status::{CommitMetrics, MemoryMetrics, MemorySnapshot, Reading};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::hint::black_box;

#[cfg(feature = "count")]
mod accounting {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    static CALLS: AtomicU64 = AtomicU64::new(0);
    static BYTES: AtomicU64 = AtomicU64::new(0);
    pub fn snapshot() -> (u64, u64) {
        (CALLS.load(Relaxed), BYTES.load(Relaxed))
    }
    #[global_allocator]
    static ALLOCATOR: Counter = Counter;
    struct Counter;
    // SAFETY: all pointers/layouts go unchanged to the same System allocator.
    // Atomic increments cannot allocate. This is a separate, untimed binary.
    unsafe impl GlobalAlloc for Counter {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            CALLS.fetch_add(1, Relaxed);
            BYTES.fetch_add(layout.size() as u64, Relaxed);
            unsafe { System.alloc(layout) }
        }
        unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
            unsafe { System.dealloc(p, layout) }
        }
        unsafe fn realloc(&self, p: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            CALLS.fetch_add(1, Relaxed);
            BYTES.fetch_add(size as u64, Relaxed);
            unsafe { System.realloc(p, layout, size) }
        }
    }
}

#[derive(Default)]
struct Sink { creates: u64, sends: u64 }
impl TraySink for Sink {
    fn create_icon(&mut self, _: &IconKey) -> Option<IconToken> {
        self.creates += 1;
        Some(IconToken(self.creates))
    }
    fn send(&mut self, _: TrayChange, _: Option<IconToken>, units: &[u16]) -> bool {
        self.sends += 1;
        black_box(units);
        true
    }
    fn destroy_icon(&mut self, _: IconToken) {}
}

const GIB: u64 = 1 << 30;
fn tick(p: &mut TrayPresenter, sink: &mut Sink, i: u64, case: &str) {
    let now = i * 2_000;
    let delta = if case == "moving" { (i % 43) * (GIB / 80) } else { 0 };
    let failed = case == "stale" && i % 12 >= 4;
    let physical = MemoryMetrics::from_total_available(16 * GIB, 6 * GIB + delta + (i % 256) * 4096);
    let snap = MemorySnapshot {
        observed_at_ms: now,
        physical: if failed { Reading::Unavailable } else { Reading::Available(physical) },
        commit: Reading::Available(CommitMetrics::new(32 * GIB, 18 * GIB + delta)),
        pagefile: Reading::Available(MemoryMetrics::from_total_used(4 * GIB, GIB)),
        system_cache: Reading::Available(MemoryMetrics::from_total_used(2 * GIB, GIB / 4)),
    };
    let cycle = TimerCycle {
        at_ms: now, mode: TimerMode::TrayAutoOff, kind: CycleKind::Periodic { tick: i },
        snapshot: if i % 2 == 0 { SnapshotKind::Heavy } else { SnapshotKind::Light },
        auto_decision: false,
    };
    p.observe_cycle(black_box(&snap), cycle, now);
    black_box(p.flush(now, sink));
    black_box((&*p, &*sink));
}

fn main() {
    // Diff across builds before comparing time. This pass also exercises rows,
    // localisation changes, short resumes and re-registration after Explorer.
    let mut trace = DefaultHasher::new();
    let mut p = TrayPresenter::default();
    let mut sink = Sink::default();
    for i in 0..4096 {
        if i % 97 == 0 {
            let _ = p.set_labels(TooltipLabels {
                russian: i % 2 == 0, physical: "RAM 🟡".repeat((i % 29) as usize),
                ..TooltipLabels::default()
            });
        }
        tick(&mut p, &mut sink, i, ["stable","moving","stale"][(i as usize / 64) % 3]);
        if i % 113 == 0 { p.note_resume(i * 2_000); }
        if i % 229 == 0 { p.taskbar_created(); }
        p.key().hash(&mut trace);
        p.tooltip().hash(&mut trace);
        for row in p.rows().iter() {
            row.text.hash(&mut trace);
            row.percent.hash(&mut trace);
        }
        (sink.creates, sink.sends).hash(&mut trace);
    }
    println!("trace,{:016x}", trace.finish());
    for case in ["stable", "moving", "stale"] {
        let mut p = TrayPresenter::default();
        let mut sink = Sink::default();
        for i in 0..256 { tick(&mut p, &mut sink, i, case); }
        #[cfg(feature = "count")]
        let start = accounting::snapshot();
        #[cfg(not(feature = "count"))]
        let start = std::time::Instant::now();
        let count = 24_000;
        for i in 256..256 + count { tick(&mut p, &mut sink, i, case); }
        #[cfg(feature = "count")]
        {
            let end = accounting::snapshot();
            println!("count,{case},{count},{},{},{},{}", end.0-start.0, end.1-start.1, sink.creates, sink.sends);
        }
        #[cfg(not(feature = "count"))]
        println!("time,{case},{count},{},{},{}", start.elapsed().as_nanos(), sink.creates, sink.sends);
    }
}
