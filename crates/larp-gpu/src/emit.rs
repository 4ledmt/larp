//! The host graphics and compute queues' operations on a thread of their
//! own (`LARP_SUBMIT_SPLIT=1`, `crate::perf_flags::submit_split`).
//!
//! `ExecuteCommandLists` is the driver's work: with the title's submissions
//! sent ahead (`crate::host::late`) the thread that submits waits for
//! nothing else of the card's, yet it still spent the driver's time in
//! every execution, signal and wait it put on a queue. With the switch on,
//! those three go into one line, in the order they were asked for, and an
//! emitter thread puts them on the queues one after the other.
//!
//! What holds the order:
//! - Every wait, execution and signal of either host queue (graphics and
//!   compute) goes through [`execute`], [`signal`] and [`wait`]: one line
//!   for both, so each queue sees its operations in the order the callers
//!   asked for them, exactly as a direct call at the same place would have
//!   put them there (the callers keep their locks around the ask).
//! - Anything else that puts work on those queues (tile mappings, the swap
//!   chain's present, the frame generation SDKs behind the present) calls
//!   [`drain`] first: every operation asked for before it is on its queue.
//!   Every swap chain present goes through [`present`], which does: a
//!   present put on the queue ahead of the list that writes its buffer
//!   hands that buffer to the screen first, and the list then writes a
//!   buffer it no longer has the right to (the device is removed with
//!   `DXGI_ERROR_ACCESS_DENIED`, 0x887A002B). Frame generation's own
//!   presents (`crate::dlssfg`, from the title's present and the pacer)
//!   are no exception.
//! - A fence value is only known to the CPU as reached once the card has
//!   run its signal, which it can only do once the emitter put it on the
//!   queue: a CPU wait for a value signalled here waits for the emitter
//!   too, never for a signal that is not coming.
//! - The emitter takes no lock but the line's own: a caller that holds any
//!   other lock while it asks or drains cannot hold the emitter up.
//! - An operation that failed is told at the next ask or drain, as the
//!   error of a direct call would have been, by the asking thread.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::{ID3D12CommandList, ID3D12CommandQueue, ID3D12Fence};

/// A line of items run in order by a thread of its own (see the module).
pub(crate) struct Fifo<T> {
    shared: Arc<Shared<T>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

struct Shared<T> {
    state: Mutex<State<T>>,
    /// Items were put in the line, or it was closed.
    pushed: Condvar,
    /// Items were run (room in the line, a drain may be over).
    ran: Condvar,
    most: usize,
}

struct State<T> {
    items: VecDeque<T>,
    /// Items put in the line and items run, since it was made.
    asked: u64,
    done: u64,
    closed: bool,
}

thread_local! {
    /// Whether this thread is a line's runner: it never waits for a line.
    static RUNNER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl<T: Send + 'static> Fifo<T> {
    /// A line of at most `most` items not run yet, run one after the
    /// other by `run` on a thread named `name`.
    pub(crate) fn spawn(name: &str, most: usize, mut run: impl FnMut(T) + Send + 'static) -> std::io::Result<Self> {
        let shared = Arc::new(Shared {
            state: Mutex::new(State { items: VecDeque::with_capacity(most.min(1024)), asked: 0, done: 0, closed: false }),
            pushed: Condvar::new(),
            ran: Condvar::new(),
            most: most.max(1),
        });
        let line = shared.clone();
        let thread = std::thread::Builder::new().name(name.to_owned()).spawn(move || {
            RUNNER.with(|r| r.set(true));
            let mut batch: Vec<T> = Vec::new();
            loop {
                {
                    let mut state = line.state.lock().unwrap_or_else(|e| e.into_inner());
                    while state.items.is_empty() && !state.closed {
                        state = line.pushed.wait(state).unwrap_or_else(|e| e.into_inner());
                    }
                    if state.items.is_empty() {
                        return;
                    }
                    batch.extend(state.items.drain(..));
                }
                let n = batch.len() as u64;
                for item in batch.drain(..) {
                    // An item that panics is left behind; the line goes on.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(item)));
                }
                let mut state = line.state.lock().unwrap_or_else(|e| e.into_inner());
                state.done += n;
                drop(state);
                line.ran.notify_all();
            }
        })?;
        Ok(Self { shared, thread: Mutex::new(Some(thread)) })
    }

    /// Puts `item` at the end of the line; waits while the line is full.
    /// After [`Fifo::close`], or on the runner itself, `item` is run here,
    /// once the line is empty.
    pub(crate) fn push(&self, item: T, run_here: impl FnOnce(T)) {
        if RUNNER.with(|r| r.get()) {
            run_here(item);
            return;
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            drop(state);
            self.drain();
            run_here(item);
            return;
        }
        while state.items.len() >= self.shared.most {
            state = self.shared.ran.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        state.items.push_back(item);
        state.asked += 1;
        drop(state);
        self.shared.pushed.notify_one();
    }

    /// Waits until every item put in the line before this call has run.
    /// Nothing to wait for on the runner itself.
    pub(crate) fn drain(&self) {
        if RUNNER.with(|r| r.get()) {
            return;
        }
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        let upto = state.asked;
        while state.done < upto {
            state = self.shared.ran.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Items put in the line and not run yet.
    pub(crate) fn waiting(&self) -> u64 {
        let state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.asked - state.done
    }

    /// Runs what the line holds, then ends its thread. Later pushes run
    /// where they are made.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn close(&self) {
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
        }
        self.shared.pushed.notify_all();
        let thread = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(thread) = thread
            && thread.thread().id() != std::thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

impl<T> Drop for Fifo<T> {
    fn drop(&mut self) {
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
        }
        self.shared.pushed.notify_all();
        if let Some(thread) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take()
            && thread.thread().id() != std::thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

/// One operation of a host queue.
enum Op {
    Execute(ID3D12CommandQueue, Vec<Option<ID3D12CommandList>>),
    Signal(ID3D12CommandQueue, ID3D12Fence, u64),
    Wait(ID3D12CommandQueue, ID3D12Fence, u64),
}

/// An operation on its way to the emitter.
struct Sent(Op);
// SAFETY: D3D12 command queues, fences and closed command lists are
// free-threaded; the emitter only calls the queue's methods with them.
unsafe impl Send for Sent {}

/// The first error a signal or wait of the emitter's got, as its HRESULT
/// (0: none yet), for the next ask or drain to tell.
static FAILED: AtomicI32 = AtomicI32::new(0);

fn run(Sent(op): Sent) {
    // SAFETY: our queues, fences and closed lists, as the callers' direct
    // calls had them.
    let result = unsafe {
        match &op {
            Op::Execute(queue, lists) => {
                queue.ExecuteCommandLists(lists);
                Ok(())
            }
            Op::Signal(queue, fence, value) => queue.Signal(fence, *value),
            Op::Wait(queue, fence, value) => queue.Wait(fence, *value),
        }
    };
    if let Err(e) = result {
        let _ = FAILED.compare_exchange(0, e.code().0, Ordering::AcqRel, Ordering::Acquire);
        tracing::error!(error = %e, "emitter: a host queue operation failed; told at the next submission");
    }
}

fn line() -> Option<&'static Fifo<Sent>> {
    static LINE: OnceLock<Option<Fifo<Sent>>> = OnceLock::new();
    LINE.get_or_init(|| {
        // Room for a frame's worth of operations: a full line holds the
        // caller back until the emitter catches up.
        match Fifo::spawn("larp-emitter", 4096, |op| {
            raise_priority();
            run(op)
        }) {
            Ok(line) => {
                tracing::info!("emitter: host queue operations go out on a thread of their own (LARP_SUBMIT_SPLIT=1)");
                Some(line)
            }
            Err(e) => {
                tracing::error!(error = %e, "emitter: no thread, host queue operations are made where asked");
                None
            }
        }
    })
    .as_ref()
}

/// The emitter must not wait behind the title's threads for a core: the
/// card waits for what it puts on the queues.
fn raise_priority() {
    thread_local! {
        static RAISED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if RAISED.with(|r| r.replace(true)) {
        return;
    }
    #[cfg(windows)]
    // SAFETY: the current thread's pseudo handle.
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
}

/// The line, where the switch is on and it has its thread.
fn on() -> Option<&'static Fifo<Sent>> {
    if crate::perf_flags::submit_split() { line() } else { None }
}

/// The error of an earlier operation of the emitter's, once.
fn failed() -> windows::core::Result<()> {
    match FAILED.swap(0, Ordering::AcqRel) {
        0 => Ok(()),
        code => Err(windows::core::Error::from_hresult(windows::core::HRESULT(code))),
    }
}

/// `queue.ExecuteCommandLists(lists)`, now or on the emitter.
///
/// # Safety
/// As the direct call: closed lists and a live queue.
pub(crate) unsafe fn execute(queue: &ID3D12CommandQueue, lists: &[Option<ID3D12CommandList>]) {
    match on() {
        Some(line) => line.push(Sent(Op::Execute(queue.clone(), lists.to_vec())), run),
        // SAFETY: the caller's.
        None => unsafe { queue.ExecuteCommandLists(lists) },
    }
}

/// `queue.Signal(fence, value)`, now or on the emitter (the error then is
/// an earlier operation's, if one failed).
///
/// # Safety
/// As the direct call.
pub(crate) unsafe fn signal(queue: &ID3D12CommandQueue, fence: &ID3D12Fence, value: u64) -> windows::core::Result<()> {
    match on() {
        Some(line) => {
            line.push(Sent(Op::Signal(queue.clone(), fence.clone(), value)), run);
            failed()
        }
        // SAFETY: the caller's.
        None => unsafe { queue.Signal(fence, value) },
    }
}

/// `queue.Wait(fence, value)`, now or on the emitter (the error then is
/// an earlier operation's, if one failed).
///
/// # Safety
/// As the direct call.
pub(crate) unsafe fn wait(queue: &ID3D12CommandQueue, fence: &ID3D12Fence, value: u64) -> windows::core::Result<()> {
    match on() {
        Some(line) => {
            line.push(Sent(Op::Wait(queue.clone(), fence.clone(), value)), run);
            failed()
        }
        // SAFETY: the caller's.
        None => unsafe { queue.Wait(fence, value) },
    }
}

/// Before work goes on the host queues another way (or the CPU needs it
/// there): every operation asked for so far is on its queue. Nothing to
/// do with the switch off.
pub(crate) fn drain() {
    if let Some(line) = on() {
        line.drain();
    }
}

/// A swap chain's present, made by `present`, behind every operation asked
/// for before it (see the module): the lists that write its buffer are on
/// the queue first. With the switch off, `present` is called at once.
pub(crate) fn present<R>(present: impl FnOnce() -> R) -> R {
    behind(on(), present)
}

/// `then`, once every item `line` was asked for before this call has run.
fn behind<T: Send + 'static, R>(line: Option<&Fifo<T>>, then: impl FnOnce() -> R) -> R {
    if let Some(line) = line {
        line.drain();
    }
    then()
}

/// Operations asked for and not on their queues yet (0 with the switch
/// off).
#[allow(dead_code)]
pub(crate) fn waiting() -> u64 {
    on().map_or(0, Fifo::waiting)
}

#[cfg(test)]
mod tests {
    use super::Fifo;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[test]
    fn items_run_in_the_order_they_were_put_in() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        let line = Fifo::spawn("test-fifo", 8, move |n: u32| s.lock().unwrap().push(n)).unwrap();
        for n in 0..1000 {
            line.push(n, |_| unreachable!());
        }
        line.drain();
        assert_eq!(*seen.lock().unwrap(), (0..1000).collect::<Vec<_>>());
        assert_eq!(line.waiting(), 0);
    }

    #[test]
    fn a_drain_waits_for_every_item_put_in_before_it() {
        let ran = Arc::new(AtomicU64::new(0));
        let r = ran.clone();
        let line = Fifo::spawn("test-fifo", 64, move |n: u64| {
            std::thread::sleep(Duration::from_micros(200));
            r.store(n, Ordering::SeqCst);
        })
        .unwrap();
        for n in 1..=50 {
            line.push(n, |_| unreachable!());
        }
        line.drain();
        // The settle point's guarantee: what was asked before the drain is done.
        assert_eq!(ran.load(Ordering::SeqCst), 50);
    }

    #[test]
    fn producers_on_several_threads_keep_each_ones_order_and_lose_nothing() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        let line = Arc::new(Fifo::spawn("test-fifo", 16, move |item: (u32, u32)| s.lock().unwrap().push(item)).unwrap());
        // A lock held around each push, as the submission lock is.
        let order = Arc::new(Mutex::new(Vec::new()));
        let threads: Vec<_> = (0..4u32)
            .map(|t| {
                let line = line.clone();
                let order = order.clone();
                std::thread::spawn(move || {
                    for n in 0..500u32 {
                        let mut asked = order.lock().unwrap();
                        line.push((t, n), |_| unreachable!());
                        asked.push((t, n));
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        line.drain();
        let seen = seen.lock().unwrap();
        // Run in exactly the order the callers asked under their lock.
        assert_eq!(*seen, *order.lock().unwrap());
        for t in 0..4u32 {
            let mine: Vec<u32> = seen.iter().filter(|i| i.0 == t).map(|i| i.1).collect();
            assert_eq!(mine, (0..500).collect::<Vec<_>>());
        }
    }

    #[test]
    fn a_full_line_holds_the_caller_back_until_the_runner_catches_up() {
        let gate = Arc::new(AtomicBool::new(false));
        let g = gate.clone();
        let line = Arc::new(
            Fifo::spawn("test-fifo", 2, move |_: u32| {
                while !g.load(Ordering::SeqCst) {
                    std::thread::yield_now();
                }
            })
            .unwrap(),
        );
        let pushed = Arc::new(AtomicU64::new(0));
        let (l, p) = (line.clone(), pushed.clone());
        let producer = std::thread::spawn(move || {
            for n in 0..10 {
                l.push(n, |_| unreachable!());
                p.fetch_add(1, Ordering::SeqCst);
            }
        });
        std::thread::sleep(Duration::from_millis(50));
        // One taken by the runner, two waiting: the rest held back.
        assert!(pushed.load(Ordering::SeqCst) <= 4, "pushed {}", pushed.load(Ordering::SeqCst));
        gate.store(true, Ordering::SeqCst);
        producer.join().unwrap();
        line.drain();
        assert_eq!(pushed.load(Ordering::SeqCst), 10);
    }

    #[test]
    fn close_runs_what_is_left_and_later_items_run_in_place() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        let line = Fifo::spawn("test-fifo", 1024, move |n: u32| {
            std::thread::sleep(Duration::from_micros(50));
            s.lock().unwrap().push(n)
        })
        .unwrap();
        for n in 0..100 {
            line.push(n, |_| unreachable!());
        }
        line.close();
        assert_eq!(*seen.lock().unwrap(), (0..100).collect::<Vec<_>>());
        let s = seen.clone();
        line.push(100, move |n| s.lock().unwrap().push(n));
        assert_eq!(seen.lock().unwrap().last(), Some(&100));
        line.drain();
    }

    #[test]
    fn a_panicking_item_does_not_stop_the_line() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        let line = Fifo::spawn("test-fifo", 8, move |n: u32| {
            if n == 3 {
                panic!("item 3");
            }
            s.lock().unwrap().push(n)
        })
        .unwrap();
        for n in 0..6 {
            line.push(n, |_| unreachable!());
        }
        line.drain();
        assert_eq!(*seen.lock().unwrap(), vec![0, 1, 2, 4, 5]);
    }

    /// The removal with 0x887A002B: frame generation put its list (which
    /// writes the swap chain's buffer) in the line and presented at once,
    /// so the present reached the queue ahead of the list. A present made
    /// through `behind` comes after everything asked before it, from this
    /// thread or another (the pacer presents while the title submits).
    #[test]
    fn a_present_goes_on_the_queue_behind_every_list_asked_before_it() {
        #[derive(Debug, PartialEq, Clone, Copy)]
        enum On {
            List(u32),
            Present(u32),
        }
        let queue = Arc::new(Mutex::new(Vec::new()));
        let q = queue.clone();
        let line = Arc::new(
            Fifo::spawn("test-fifo", 64, move |n: u32| {
                // A slow driver: the line is still busy when the present is asked.
                std::thread::sleep(Duration::from_micros(300));
                q.lock().unwrap().push(On::List(n));
            })
            .unwrap(),
        );
        let title = {
            let line = line.clone();
            std::thread::spawn(move || {
                for n in 100..120 {
                    line.push(n, |_| unreachable!());
                }
            })
        };
        for frame in 0..5u32 {
            // Frame generation's list writes the buffer, then the present.
            line.push(frame, |_| unreachable!());
            let asked = line.shared.state.lock().unwrap().asked;
            super::behind(Some(&*line), || {
                let done = line.shared.state.lock().unwrap().done;
                assert!(done >= asked, "present {frame} ahead of {} lists asked before it", asked - done);
                queue.lock().unwrap().push(On::Present(frame));
            });
        }
        title.join().unwrap();
        line.drain();
        let queue = queue.lock().unwrap();
        for frame in 0..5u32 {
            let list = queue.iter().position(|o| *o == On::List(frame)).unwrap();
            let present = queue.iter().position(|o| *o == On::Present(frame)).unwrap();
            assert!(list < present, "frame {frame}: present at {present}, its list at {list}: {queue:?}");
        }
    }

    #[test]
    fn without_a_line_a_present_is_made_at_once() {
        let made = super::behind(None::<&Fifo<u32>>, || 7);
        assert_eq!(made, 7);
    }

    /// Every swap chain present of the crate goes through `emit::present`:
    /// a bare one would again put a present on the queue ahead of the
    /// lists still in the line.
    #[test]
    fn every_present_in_the_crate_goes_behind_the_line() {
        fn files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    files(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut all = Vec::new();
        files(&src, &mut all);
        let mut bare = Vec::new();
        let mut found = 0;
        for path in all {
            if path.file_name().is_some_and(|n| n == "emit.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            for (i, line) in lines.iter().enumerate() {
                let code = line.split("//").next().unwrap_or("");
                if !(code.contains(".Present(") || code.contains(".Present1(")) {
                    continue;
                }
                found += 1;
                let from = i.saturating_sub(8);
                if !lines[from..=i].iter().any(|l| l.contains("crate::emit::present(")) {
                    bare.push(format!("{}:{}", path.display(), i + 1));
                }
            }
        }
        assert!(found >= 2, "the host's and frame generation's presents were not found");
        assert!(bare.is_empty(), "presents not made through crate::emit::present: {bare:?}");
    }

    #[test]
    fn a_drain_on_the_runner_does_not_wait_for_itself() {
        let line: Arc<Mutex<Option<Arc<Fifo<u32>>>>> = Arc::new(Mutex::new(None));
        let done = Arc::new(AtomicU64::new(0));
        let (l, d) = (line.clone(), done.clone());
        let fifo = Arc::new(
            Fifo::spawn("test-fifo", 8, move |n: u32| {
                if let Some(me) = l.lock().unwrap().clone() {
                    me.drain();
                }
                d.fetch_add(u64::from(n), Ordering::SeqCst);
            })
            .unwrap(),
        );
        *line.lock().unwrap() = Some(fifo.clone());
        fifo.push(1, |_| unreachable!());
        fifo.push(2, |_| unreachable!());
        fifo.drain();
        assert_eq!(done.load(Ordering::SeqCst), 3);
        *line.lock().unwrap() = None;
    }
}
