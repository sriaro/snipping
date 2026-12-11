use std::any::Any;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use windows::Win32::System::Threading::THREAD_PRIORITY;

const MIN_PARALLEL_BYTES: usize = 192 * 1024;

pub fn workers() -> usize {
    thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(1).max(1)).min(16)
}

pub fn lower_priority() {
    set_priority(windows::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL);
}

fn callers_priority() -> THREAD_PRIORITY {
    use windows::Win32::System::Threading::{GetCurrentThread, GetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
    match unsafe { GetThreadPriority(GetCurrentThread()) } {
        i32::MAX => THREAD_PRIORITY_BELOW_NORMAL,
        p => THREAD_PRIORITY(p),
    }
}

fn set_priority(priority: THREAD_PRIORITY) {
    use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority};
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), priority);
    }
}

type Spawn<'a> = dyn Fn(Box<dyn FnOnce() + Send>) + Sync + 'a;

struct Shared {
    state: Mutex<State>,
    through: Condvar,
    work: *const (),
    spawn: *const (),
    priority: THREAD_PRIORITY,
}

#[derive(Default)]
struct State {
    to_start: usize,
    at_work: usize,
    closed: bool,
    panic: Option<Box<dyn Any + Send>>,
}

unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

pub(crate) fn lock<T>(state: &Mutex<T>) -> MutexGuard<'_, T> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn share(helpers: usize, work: &(dyn Fn() + Sync), spawn: &Spawn<'_>) {
    let shared = Arc::new(Shared {
        state: Mutex::new(State { to_start: helpers, ..State::default() }),
        through: Condvar::new(),
        work: &work as *const &(dyn Fn() + Sync) as *const (),
        spawn: &spawn as *const &Spawn<'_> as *const (),
        priority: callers_priority(),
    });
    struct Close<'a>(&'a Shared);
    impl Drop for Close<'_> {
        fn drop(&mut self) {
            let mut s = lock(&self.0.state);
            s.closed = true;
            while s.at_work > 0 {
                s = self.0.through.wait(s).unwrap_or_else(PoisonError::into_inner);
            }
        }
    }
    let close = Close(&shared);
    start_two(&shared, spawn);
    work();
    drop(close);
    let panic = lock(&shared.state).panic.take();
    if let Some(panic) = panic {
        std::panic::resume_unwind(panic);
    }
}

fn start_two(shared: &Arc<Shared>, spawn: &Spawn<'_>) {
    let n = {
        let mut s = lock(&shared.state);
        let n = if s.closed { 0 } else { s.to_start.min(2) };
        s.to_start -= n;
        n
    };
    for _ in 0..n {
        let shared = Arc::clone(shared);
        spawn(Box::new(move || helper(&shared)));
    }
}

fn helper(shared: &Arc<Shared>) {
    set_priority(shared.priority);
    {
        let mut s = lock(&shared.state);
        if s.closed {
            return;
        }
        s.at_work += 1;
    }
    let (work, spawn) = unsafe { (*(shared.work as *const &(dyn Fn() + Sync)), *(shared.spawn as *const &Spawn<'_>)) };
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        start_two(shared, spawn);
        work();
    }))
    .err();
    let mut s = lock(&shared.state);
    s.at_work -= 1;
    s.panic = s.panic.take().or(panic);
    if s.closed && s.at_work == 0 {
        shared.through.notify_one();
    }
}

const IDLE: std::time::Duration = std::time::Duration::from_secs(2);

type Job = Box<dyn FnOnce() + Send>;

struct Pool {
    state: Mutex<PoolState>,
    wake: Condvar,
}

#[derive(Default)]
struct PoolState {
    queue: std::collections::VecDeque<Job>,
    idle: usize,
    alive: usize,
}

fn pool() -> &'static Pool {
    static POOL: std::sync::OnceLock<Pool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| Pool { state: Mutex::new(PoolState::default()), wake: Condvar::new() })
}

fn spawn(helper: Job) {
    enqueue(helper, false);
}

pub(crate) fn spawn_value<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> std::sync::mpsc::Receiver<T> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let priority = callers_priority();
    enqueue(
        Box::new(move || {
            set_priority(priority);
            let _ = tx.send(job());
        }),
        true,
    );
    rx
}

impl PoolState {
    fn submit(&mut self, job: Job, start: impl FnOnce() -> bool) -> Result<(), Job> {
        if self.idle <= self.queue.len() && self.alive < workers() && start() {
            self.alive += 1;
        }
        if self.alive == 0 {
            return Err(job);
        }
        self.queue.push_back(job);
        Ok(())
    }
}

fn enqueue(helper: Job, run_if_empty: bool) {
    let pool = pool();
    let queued = lock(&pool.state).submit(helper, || {
        thread::Builder::new().name("snipping-par".into()).spawn(move || serve(pool)).is_ok()
    });
    match queued {
        Ok(()) => pool.wake.notify_one(),
        Err(run) if run_if_empty => {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
        }
        Err(_) => {}
    }
}

fn serve(pool: &'static Pool) {
    let mut s = lock(&pool.state);
    loop {
        if let Some(job) = s.queue.pop_front() {
            drop(s);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
            s = lock(&pool.state);
            continue;
        }
        s.idle += 1;
        let (guard, timeout) = pool.wake.wait_timeout(s, IDLE).unwrap_or_else(PoisonError::into_inner);
        s = guard;
        s.idle -= 1;
        if timeout.timed_out() && s.queue.is_empty() {
            s.alive -= 1;
            return;
        }
    }
}

pub fn rows<T: Send>(data: &mut [T], row_len: usize, f: impl Fn(usize, &mut [T]) + Sync) {
    if row_len == 0 || data.is_empty() {
        return;
    }
    let bytes = std::mem::size_of_val(data);
    let (threads, per) = row_bands(data.len() / row_len, bytes);
    each_band(data.chunks_mut(per * row_len), threads, |block, chunk| {
        for (i, row) in chunk.chunks_exact_mut(row_len).enumerate() {
            f(block * per + i, row);
        }
    });
}

pub(crate) fn row_bands(rows: usize, bytes: usize) -> (usize, usize) {
    let threads = band_workers(rows, bytes);
    let per = if threads == 1 { rows } else { rows.div_ceil(threads * 4) };
    (threads, per.max(1))
}

fn band_workers(bands: usize, bytes: usize) -> usize {
    if bytes < MIN_PARALLEL_BYTES { 1 } else { workers().min(bands).max(1) }
}

pub fn bands<T: Send>(data: &mut [T], band_len: usize, f: impl Fn(usize, &mut [T]) + Sync) {
    if band_len == 0 || data.is_empty() {
        return;
    }
    let threads = band_workers(data.len().div_ceil(band_len), std::mem::size_of_val(data));
    each_band(data.chunks_mut(band_len), threads, f);
}

pub(crate) fn each_band<I: Iterator + Send>(chunks: I, threads: usize, f: impl Fn(usize, I::Item) + Sync) {
    let chunks = chunks.enumerate();
    if threads == 1 {
        for (i, chunk) in chunks {
            f(i, chunk);
        }
        return;
    }
    let queue = Mutex::new(chunks);
    let work = || {
        while let Some((i, chunk)) = queue.lock().ok().and_then(|mut q| q.next()) {
            f(i, chunk);
        }
    };
    share(threads - 1, &work, &spawn);
}

pub fn ranges<R: Send>(n: usize, min_per_thread: usize, f: impl Fn(std::ops::Range<usize>) -> R + Sync) -> Vec<R> {
    let t = workers().min(n.div_ceil(min_per_thread.max(1))).max(1);
    if t == 1 {
        return vec![f(0..n)];
    }
    let parts = (t * 4).min(n);
    let per = n.div_ceil(parts);
    let next = AtomicUsize::new(0);
    let done = Mutex::new(Vec::with_capacity(parts));
    let work = || {
        let mut mine = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let (a, b) = (i * per, ((i + 1) * per).min(n));
            if a >= n {
                break;
            }
            mine.push((i, f(a..b)));
        }
        lock(&done).append(&mut mine);
    };
    share(t - 1, &work, &spawn);
    let mut done = done.into_inner().unwrap_or_else(PoisonError::into_inner);
    done.sort_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, r)| r).collect()
}

pub(crate) fn parallel_pair<A: Send, B: Send>(first: impl FnOnce() -> A + Send, second: impl FnOnce() -> B + Send, lightweight: bool) -> (A, B) {
    let a = Mutex::new((Some(first), None));
    let b = Mutex::new((Some(second), None));
    let run = |first_slot| {
        if first_slot {
            let mut a = lock(&a);
            if let Some(f) = a.0.take() {
                a.1 = Some(std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)));
            }
        } else {
            let mut b = lock(&b);
            if let Some(f) = b.0.take() {
                b.1 = Some(std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)));
            }
        }
    };
    if lightweight {
        each_band([true, false].into_iter(), 2, |_, first_slot| run(first_slot));
    } else {
        ranges(2, 1, |slots| slots.for_each(|slot| run(slot == 0)));
    }
    let a = a.into_inner().unwrap_or_else(PoisonError::into_inner).1.unwrap().unwrap_or_else(|e| std::panic::resume_unwind(e));
    let b = b.into_inner().unwrap_or_else(PoisonError::into_inner).1.unwrap().unwrap_or_else(|e| std::panic::resume_unwind(e));
    (a, b)
}

pub fn blur_rgba(data: &mut [u8], w: usize, h: usize, radius: usize) {
    if w == 0 || h == 0 || radius == 0 || w.checked_mul(h).and_then(|n| n.checked_mul(4)) != Some(data.len()) {
        return;
    }
    let mut tmp = vec![0u8; data.len()];
    let rb = w * 4;
    for _ in 0..3 {
        rows(&mut tmp, rb, |y, row| blur_row(&data[y * rb..(y + 1) * rb], row, radius));
        box_v(&tmp, data, w, h, radius);
    }
}

const RECIP_BITS: u32 = 40;
const RECIP_MAX_R: usize = 32_767;

fn blur_recip(win: u64) -> u64 {
    (1u64 << RECIP_BITS).div_ceil(win)
}

fn span_weights(pos: usize, r: usize, len: usize) -> (u64, std::ops::Range<usize>, u64) {
    let win = (r as u64).saturating_mul(2).saturating_add(1);
    if len <= 1 {
        return (win, 0..0, 0);
    }
    let lo = pos as i128 - r as i128;
    let hi = pos as i128 + r as i128;
    let left_end = hi.min(0);
    let c0 = if lo <= left_end { (left_end - lo + 1) as u64 } else { 0 };
    let mid_lo = lo.max(1) as usize;
    let mid_hi = hi.min((len - 2) as i128);
    let mid = if (mid_lo as i128) <= mid_hi { mid_lo..(mid_hi as usize + 1) } else { 0..0 };
    let right_start = lo.max((len - 1) as i128);
    let c_last = if hi >= right_start { (hi - right_start + 1) as u64 } else { 0 };
    (c0, mid, c_last)
}

fn box_v(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: usize) {
    let row_bytes = w * 4;
    let win = (r as u64).saturating_mul(2).saturating_add(1);
    let half = win / 2;
    let band_rows = if dst.len() < MIN_PARALLEL_BYTES || workers() <= 1 { h } else { h.div_ceil(workers() * 2).max(r.saturating_mul(2).max(32)) };
    let r_signed = r.min(isize::MAX as usize) as isize;
    let row_slice = |y: isize| -> &[u8] { &src[y.clamp(0, h as isize - 1) as usize * row_bytes..][..row_bytes] };
    bands(dst, band_rows * row_bytes, |band_idx, chunk| {
        let y0 = band_idx * band_rows;
        let count = chunk.len() / row_bytes;
        let (c0, mid, c_last) = span_weights(y0, r, h);
        macro_rules! pass_v {
            ($t:ty, $s:ident, $px:expr) => {{
                let mut sum = vec![0 as $t; row_bytes];
                for (d, &v) in sum.iter_mut().zip(row_slice(0)) {
                    *d = c0 as $t * <$t>::from(v);
                }
                for dy in mid {
                    for (d, &v) in sum.iter_mut().zip(row_slice(dy as isize)) {
                        *d += <$t>::from(v);
                    }
                }
                if c_last > 0 {
                    for (d, &v) in sum.iter_mut().zip(row_slice((h - 1) as isize)) {
                        *d += c_last as $t * <$t>::from(v);
                    }
                }
                for i in 0..count {
                    let y = (y0 + i) as isize;
                    let out = &mut chunk[i * row_bytes..(i + 1) * row_bytes];
                    for (o, &$s) in out.iter_mut().zip(&sum) {
                        *o = $px;
                    }
                    if i + 1 < count {
                        let (add, sub) = (row_slice(y + r_signed + 1), row_slice(y - r_signed));
                        for ((d, &a), &b) in sum.iter_mut().zip(add).zip(sub) {
                            *d = *d + <$t>::from(a) - <$t>::from(b);
                        }
                    }
                }
            }};
        }
        if r <= RECIP_MAX_R {
            let (half32, inv) = (half as u32, blur_recip(win));
            pass_v!(u32, s, ((u64::from(s + half32) * inv) >> RECIP_BITS) as u8);
        } else {
            pass_v!(u64, s, ((s + half) / win) as u8);
        }
    });
}

fn blur_row(src: &[u8], dst: &mut [u8], r: usize) {
    let w = src.len() / 4;
    let win = (r as u64).saturating_mul(2).saturating_add(1);
    let half = win / 2;
    let r_signed = r.min(isize::MAX as usize) as isize;
    let (c0, mid, c_last) = span_weights(0, r, w);
    let mut sum = [0u64; 4];
    for k in 0..4 {
        sum[k] = c0 * u64::from(src[k]);
    }
    for dx in mid {
        let p = dx * 4;
        for k in 0..4 {
            sum[k] += u64::from(src[p + k]);
        }
    }
    if c_last > 0 {
        let p = (w - 1) * 4;
        for k in 0..4 {
            sum[k] += c_last * u64::from(src[p + k]);
        }
    }
    let px = |i: isize| -> [u64; 4] {
        let p = i.clamp(0, w as isize - 1) as usize * 4;
        [u64::from(src[p]), u64::from(src[p + 1]), u64::from(src[p + 2]), u64::from(src[p + 3])]
    };
    macro_rules! pass_h {
        ($init:expr, $t:ty, $s:ident, $px:expr) => {{
            let mut sum: [$t; 4] = $init;
            for x in 0..w {
                for k in 0..4 {
                    let $s = sum[k];
                    dst[x * 4 + k] = $px;
                }
                let (add, sub) = (px(x as isize + r_signed + 1), px(x as isize - r_signed));
                for k in 0..4 {
                    sum[k] = sum[k] + add[k] as $t - sub[k] as $t;
                }
            }
        }};
    }
    if r <= RECIP_MAX_R {
        let (half32, inv) = (half as u32, blur_recip(win));
        pass_h!(sum.map(|v| v as u32), u32, s, ((u64::from(s + half32) * inv) >> RECIP_BITS) as u8);
    } else {
        pass_h!(sum, u64, s, ((s + half) / win) as u8);
    }
}
