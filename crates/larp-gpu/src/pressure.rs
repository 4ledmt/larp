//! Reactive VRAM pressure governor (`LARP_VRAM_GOVERNOR=1`, off by default).
//!
//! Placement checks (`crate::cardmem`) run at resource creation time, so when
//! external apps shrink the DXGI local budget mid-session on 8 GiB GPUs, WDDM
//! can evict hot frame resources to shared system memory. When enabled, this
//! module samples live DXGI budget, local usage, and shared usage once a second
//! with a hysteresis state machine (`Normal -> Tight -> Over -> Recover`).
//!
//! Strict allow-list: cold streamed-texture D3D12MA heaps (`Priority::Low`,
//! restored on reuse/recovery), empty on-card placed-buffer heaps, and spare
//! on-card scratch chunks. Render targets, depth, alias pool, frame gen, ray
//! tracing, title copies, and PC RAM caches are never reclaimed.

use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use crate::cardmem::Class;
use crate::hostmem::Pool;

const MIB: u64 = 1 << 20;
const TIGHT_SAMPLES: u32 = 2;
const BUDGET_FALL: u64 = 256 * MIB;
const SHARED_RISE: u64 = 256 * MIB;
const NEAR_BUDGET: u64 = 128 * MIB;
const BASELINE_ROOM: u64 = 512 * MIB;
const CALM_MARGIN: u64 = 256 * MIB;
const CALM_FOR_MS: u64 = 5_000;
const COOLDOWN_MS: u64 = 10_000;
pub(crate) const MOST_DROP: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub(crate) enum Level { #[default] Normal = 0, Tight = 1, Over = 2, Recover = 3 }

impl Level {
    fn from_u8(v: u8) -> Level {
        match v { 1 => Level::Tight, 2 => Level::Over, 3 => Level::Recover, _ => Level::Normal }
    }
    pub(crate) fn name(self) -> &'static str {
        match self { Level::Normal => "normal", Level::Tight => "tight", Level::Over => "over", Level::Recover => "recover" }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Sample { pub(crate) budget: u64, pub(crate) used: u64, pub(crate) shared: u64, pub(crate) target: u64, pub(crate) ms: u64 }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct History {
    pub(crate) level: Level,
    pub(crate) drop: u32,
    over_target: u32,
    last_budget: u64,
    baseline_shared: Option<u64>,
    changed_ms: Option<u64>,
    calm_since_ms: Option<u64>,
}

impl History {
    const fn new() -> History {
        History { level: Level::Normal, drop: 0, over_target: 0, last_budget: 0, baseline_shared: None, changed_ms: None, calm_since_ms: None }
    }

    pub(crate) fn advance(&mut self, s: Sample, level: Level, a: Actions) {
        self.over_target = if s.used > s.target { self.over_target.saturating_add(1) } else { 0 };
        self.last_budget = s.budget;
        self.calm_since_ms = calm(s).then(|| self.calm_since_ms.unwrap_or(s.ms));
        if level != self.level || a.texture_drop != self.drop {
            self.changed_ms = Some(s.ms);
        }
        if level == Level::Normal && s.used.saturating_add(BASELINE_ROOM) < s.budget {
            self.baseline_shared = Some(s.shared);
        }
        self.level = level;
        self.drop = a.texture_drop;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Actions { pub(crate) release_empty: bool, pub(crate) demote_cold: bool, pub(crate) texture_drop: u32 }

fn calm(s: Sample) -> bool {
    s.used.saturating_add(CALM_MARGIN) < s.target
}

/// Pure pressure transition over live DXGI sample `s` and prior history `h`.
pub(crate) fn decide(s: Sample, h: &History) -> (Level, Actions) {
    let tight = (s.used > s.target && h.over_target.saturating_add(1) >= TIGHT_SAMPLES)
        || (h.last_budget != 0 && h.last_budget >= s.budget.saturating_add(BUDGET_FALL));
    let over = s.used > s.budget
        || (h.baseline_shared.is_some_and(|b| s.shared.saturating_sub(b) >= SHARED_RISE)
            && s.used.saturating_add(NEAR_BUDGET) >= s.budget);
    let cooled = h.changed_ms.is_none_or(|at| s.ms.saturating_sub(at) >= COOLDOWN_MS);
    let calm_long = calm(s) && h.calm_since_ms.is_some_and(|at| s.ms.saturating_sub(at) >= CALM_FOR_MS);
    let (level, drop) = match h.level {
        _ if !cooled => (h.level, h.drop),
        Level::Normal if over => (Level::Over, h.drop),
        Level::Normal if tight => (Level::Tight, h.drop),
        Level::Tight if over => (Level::Over, h.drop),
        Level::Tight | Level::Over if calm(s) => (Level::Recover, h.drop),
        Level::Over if over && h.drop < MOST_DROP => (Level::Over, h.drop + 1),
        Level::Recover if over => (Level::Over, h.drop),
        Level::Recover if tight => (Level::Tight, h.drop),
        Level::Recover if h.drop > 0 => (Level::Recover, h.drop - 1),
        Level::Recover if calm_long => (Level::Normal, 0),
        _ => (h.level, h.drop),
    };
    let pressed = matches!(level, Level::Tight | Level::Over);
    (level, Actions { release_empty: pressed, demote_cold: pressed, texture_drop: drop.min(MOST_DROP) })
}

/// Strict allow-list: only streamed-texture heaps (and cache class) may be demoted.
pub(crate) fn eligible(pool: Pool) -> bool {
    pool == Pool::Streamed || crate::cardmem::class(pool) == Class::Cache
}

/// Picks up to `most` coldest heaps unused for `cold_frames` to demote, and warmed-up demoted heaps to restore.
pub(crate) fn victims(heats: &[(u64, bool)], frame: u64, cold_frames: u64, most: usize) -> (Vec<usize>, Vec<usize>) {
    let cold = |last: u64| frame.saturating_sub(last) >= cold_frames;
    let mut lower: Vec<usize> = (0..heats.len()).filter(|&i| !heats[i].1 && cold(heats[i].0)).collect();
    lower.sort_by_key(|&i| (heats[i].0, i));
    lower.truncate(most);
    let raise = (0..heats.len()).filter(|&i| heats[i].1 && !cold(heats[i].0)).collect();
    (lower, raise)
}

fn release_due(ms: u64, last: Option<u64>) -> bool {
    last.is_none_or(|at| ms.saturating_sub(at) >= COOLDOWN_MS)
}

pub(crate) fn flag_on(value: Option<&str>) -> bool {
    value.map(str::trim).is_some_and(|v| {
        v == "1" || v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
    })
}

/// `LARP_VRAM_GOVERNOR=1`: opt-in reactive VRAM pressure governor (off by default).
#[inline]
pub(crate) fn governor() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = flag_on(std::env::var("LARP_VRAM_GOVERNOR").ok().as_deref());
        if on {
            tracing::info!("card memory: reactive VRAM pressure governor enabled (LARP_VRAM_GOVERNOR)");
        }
        on
    })
}

pub(crate) fn level() -> Level {
    Level::from_u8(LEVEL.load(Relaxed))
}

static LEVEL: AtomicU8 = AtomicU8::new(Level::Normal as u8);
static RELEASED_AT: AtomicU64 = AtomicU64::new(0);
static COUNTS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8]; // [heaps, heap_b, chunks, chunk_b, lo, lo_b, samples, changes]
static HISTORY: Mutex<History> = Mutex::new(History::new());
static START: OnceLock<Instant> = OnceLock::new();

/// Samples live DXGI figures once a second when the governor is enabled.
pub(crate) fn second() {
    if !governor() {
        return;
    }
    let Some(host) = crate::host::host_if_initialized() else { return };
    let Some(f) = crate::cardmem::figures() else { return };
    let Some([_, _, _, shared]) = host.video_memory() else { return };
    let ms = START.get_or_init(Instant::now).elapsed().as_millis() as u64;
    let s = Sample { budget: f.budget, used: f.used, shared, target: f.target(), ms };
    let (was, level, actions) = {
        let mut h = HISTORY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let was = *h;
        let (level, actions) = decide(s, &h);
        h.advance(s, level, actions);
        (was, level, actions)
    };
    COUNTS[6].fetch_add(1, Relaxed);
    LEVEL.store(level as u8, Relaxed);
    apply(ms, actions);
    if level != was.level || actions.texture_drop != was.drop {
        COUNTS[7].fetch_add(1, Relaxed);
        tracing::info!(
            "card memory pressure: {} -> {} (texture detail {} levels down); budget {} MB, target {} MB, in use {} MB, shared {} MB",
            was.level.name(), level.name(), actions.texture_drop,
            s.budget >> 20, s.target >> 20, s.used >> 20, s.shared >> 20,
        );
    }
}

fn apply(ms: u64, a: Actions) {
    if a.release_empty {
        let last = RELEASED_AT.load(Relaxed);
        if release_due(ms, (last != 0).then_some(last)) {
            RELEASED_AT.store(ms.max(1), Relaxed);
            let (heaps, heap_b) = crate::heaps::release_empty();
            let (chunks, chunk_b) = crate::host::release_spare_scratch();
            for (i, n) in [heaps, heap_b, chunks, chunk_b].into_iter().enumerate() { COUNTS[i].fetch_add(n, Relaxed); }
            tracing::debug!("card memory pressure: released {heaps} card heaps ({} MB) and {chunks} card scratch ({} MB)", heap_b >> 20, chunk_b >> 20);
        }
    }
    let (lo, lo_b) = crate::texheap::govern(a.demote_cold);
    COUNTS[4].store(lo, Relaxed);
    COUNTS[5].store(lo_b, Relaxed);
    crate::cardmem::govern_texture_drop(a.texture_drop);
}

/// Appended to the debug `hostmem` account line; empty when the governor is off.
pub(crate) fn line() -> String {
    if !governor() {
        return String::new();
    }
    let c = COUNTS.each_ref().map(|n| n.load(Relaxed));
    format!(
        "; pressure governor: {}, {} samples, {} changes; low-priority texture heaps {} ({} MB); released {} empty card buffer heaps ({} MB) and {} spare card scratch chunks ({} MB)",
        level().name(), c[6], c[7], c[4], c[5] >> 20, c[0], c[1] >> 20, c[2], c[3] >> 20,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(budget_mb: u64, used_mb: u64, shared_mb: u64, ms: u64) -> Sample {
        let budget = budget_mb * MIB;
        let f = crate::cardmem::Figures { budget, system: budget, used: used_mb * MIB };
        Sample { budget, used: f.used, shared: shared_mb * MIB, target: f.target(), ms }
    }
    fn run(samples: &[Sample]) -> Vec<(Level, u32)> {
        let mut h = History::new();
        samples.iter().map(|&s| { let (l, a) = decide(s, &h); h.advance(s, l, a); (l, a.texture_drop) }).collect()
    }
    fn steady(b: u64, u: u64, sh: u64, from: u64, secs: u64) -> Vec<Sample> {
        (0..secs).map(|i| sample(b, u, sh, from + i * 1000)).collect()
    }

    #[test]
    fn off_by_default_and_flag_parsing() {
        assert!(!flag_on(None));
        for off in ["", "0", "off", "false", "no", "2"] { assert!(!flag_on(Some(off))); }
        for on in ["1", "on", "ON", "true", "yes", " 1 ", "on\r\n"] { assert!(flag_on(Some(on))); }
        if std::env::var_os("LARP_VRAM_GOVERNOR").is_none() {
            assert!(!governor() && level() == Level::Normal && line().is_empty());
        }
    }

    #[test]
    fn state_machine_hysteresis_cooldown_and_recovery() {
        assert!(run(&steady(7128, 3000, 400, 0, 30)).iter().all(|&l| l == (Level::Normal, 0)));
        assert_eq!(run(&[sample(6000, 5700, 300, 0), sample(6000, 5700, 300, 1000)]), [(Level::Normal, 0), (Level::Tight, 0)]);
        assert!(run(&[sample(6000, 5700, 300, 0), sample(6000, 5000, 300, 1000), sample(6000, 5700, 300, 2000)]).iter().all(|&l| l == (Level::Normal, 0)));
        assert_eq!(run(&[sample(7128, 3000, 300, 0), sample(7128 - 256, 3000, 300, 1000)])[1], (Level::Tight, 0));
        assert_eq!(run(&[sample(7128, 3000, 300, 0), sample(7128 - 255, 3000, 300, 1000)])[1], (Level::Normal, 0));
        assert_eq!(run(&[sample(6000, 3000, 300, 0), sample(6000, 6100, 300, 1000)])[1], (Level::Over, 0));

        // Shared spill triggers Over only near budget; sustained Over steps texture detail 0->1->2 and Recover steps 2->1->0->Normal.
        let mut roomy = steady(7128, 3000, 500, 0, 5);
        roomy.extend(steady(7128, 5000, 1500, 5000, 5));
        assert!(run(&roomy).iter().all(|&l| l == (Level::Normal, 0)));
        let mut s = steady(7128, 3021, 587, 0, 10);
        s.extend(steady(5296, 5200, 1850, 10_000, 30));
        s.extend(steady(7128, 3000, 1000, 40_000, 40));
        let lv = run(&s);
        assert_eq!((lv[10], lv[19], lv[20], lv[30], lv[40], lv[50], lv[60], lv[69], lv[70]),
            ((Level::Over, 0), (Level::Over, 0), (Level::Over, 1), (Level::Over, 2),
             (Level::Recover, 2), (Level::Recover, 1), (Level::Recover, 0), (Level::Recover, 0), (Level::Normal, 0)));

        // Anti-flap, cooldown >= COOLDOWN_MS, and 5s calm window for Recover -> Normal.
        let osc: Vec<Sample> = (0..120).map(|i| sample(if i % 2 == 0 { 7000 } else { 6800 }, 5000, 900, i * 1000)).collect();
        assert!(run(&osc).iter().all(|&l| l == (Level::Normal, 0)));
        let (mut h, mut last, mut ms) = (History::new(), None::<u64>, 0u64);
        for (b, u, sh) in [(7128, 3000, 400), (5296, 5200, 1850), (6047, 5750, 1000), (7128, 2000, 400)].into_iter().cycle().take(60) {
            let x = sample(b, u, sh, ms);
            let (l, a) = decide(x, &h);
            if l != h.level || a.texture_drop != h.drop {
                if let Some(at) = last { assert!(ms - at >= COOLDOWN_MS); }
                last = Some(ms);
            }
            h.advance(x, l, a);
            ms += 1000;
        }
        let h_rec = History { level: Level::Recover, calm_since_ms: None, changed_ms: Some(0), ..History::new() };
        assert_eq!(decide(sample(6000, 3000, 300, 60_000), &h_rec).0, Level::Recover);
    }

    #[test]
    fn allow_list_victims_and_release_spacing() {
        for pool in crate::hostmem::POOLS { assert_eq!(eligible(pool), pool == Pool::Streamed, "{pool:?}"); }
        for l in [Level::Normal, Level::Tight, Level::Over, Level::Recover] { assert_eq!(Level::from_u8(l as u8), l); }
        let heats = [(990, false), (100, false), (500, false), (995, true), (10, true), (300, false)];
        assert_eq!(victims(&heats, 1000, 60, 8), (vec![1, 5, 2], vec![3]));
        assert_eq!(victims(&heats, 1000, 60, 2).0, [1, 5]);
        assert_eq!(victims(&[(0, false)], 0, 60, 8).0, Vec::<usize>::new());
        assert_eq!(victims(&[(10, true)], 1000, 60, 8), (Vec::new(), Vec::new()));
        assert!(release_due(0, None) && !release_due(15_000, Some(10_000)) && release_due(20_000, Some(10_000)));
    }
}
