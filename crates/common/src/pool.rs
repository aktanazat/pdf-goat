//! Adaptive page-parallel map, each worker reading through a handle of its own.
//!
//! Pages run one by one on the caller's handle. Once the run has taken longer than
//! [`PoolTuning::switch_after`] and at least [`PoolTuning::min_pages`] pages remain, the rest
//! go to up to [`PoolTuning::max_workers`] threads, each with a handle of its own, in sixteen
//! chunks per worker. Results come back in page order; when chunks fail, the error of the
//! first failing chunk in page order wins.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::GoatError;
use crate::py::{PyInt, parse_int};

/// One page task: what a worker opens, and what it computes for one page.
pub trait PageTask: Sync {
    /// A worker's own handle: the open document and whatever else the task reads.
    type Doc;
    /// One page's result.
    type Value: Send;

    /// Opens a handle. Every pool worker opens its own; the sequential start uses the
    /// caller's.
    fn open(&self) -> Result<Self::Doc, GoatError>;

    /// Computes one page, `index` 0-based.
    fn page(&self, doc: &mut Self::Doc, index: usize) -> Result<Self::Value, GoatError>;
}

/// When the map switches to threads, and how many it uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolTuning {
    /// Most threads the pool starts; 1 or fewer keeps every run sequential.
    pub max_workers: usize,
    /// Fewest pages that must remain for the pool to start.
    pub min_pages: usize,
    /// Sequential time before the pool starts. Zero starts it after the first page;
    /// `Duration::MAX` never starts it.
    pub switch_after: Duration,
}

/// Default worker ceiling before the CPU cap, as `PDF_GOAT_WORKERS` documents it.
const DEFAULT_WORKERS: i64 = 8;

impl PoolTuning {
    /// Defaults: 200 ms, 8 pages, and `min(workers, CPU count)` threads, where
    /// `workers` is the `PDF_GOAT_WORKERS` value (`None` when unset, meaning 8).
    ///
    /// A value `int()` rejects fails with Python's `ValueError`.
    pub fn from_setting(workers: Option<&str>) -> Result<Self, GoatError> {
        let requested = match workers {
            Some(text) => parse_int(text)?,
            None => PyInt::Small(DEFAULT_WORKERS),
        };
        let cpus = thread::available_parallelism().map_or(1, usize::from);
        let max_workers = match &requested {
            PyInt::Small(value) => usize::try_from(*value).map_or(0, |value| value.min(cpus)),
            PyInt::Huge(_) if requested.is_negative() => 0,
            PyInt::Huge(_) => cpus,
        };
        Ok(Self {
            max_workers,
            min_pages: 2,
            switch_after: Duration::from_millis(200),
        })
    }

    /// Tuning for heavy per-page operations (render, visual compare, OCR) where even
    /// 2-7 page documents benefit immediately from parallel workers without waiting.
    pub fn for_heavy(self) -> Self {
        Self {
            max_workers: self.max_workers,
            min_pages: 2,
            switch_after: Duration::ZERO,
        }
    }

    fn switch_now(&self, remaining: usize, started: Instant) -> bool {
        self.max_workers > 1
            && remaining >= self.min_pages
            && (self.switch_after.is_zero() || started.elapsed() > self.switch_after)
    }
}

/// Where a map saves what it computed, as it goes.
pub(crate) trait Store<V>: Sync {
    /// A saving handle of one thread's own.
    type Handle;

    /// Opens a pool worker's handle.
    fn open(&self) -> Self::Handle;

    /// Saves computed pages; `indices` and `values` pair up.
    fn save(&self, handle: &Self::Handle, indices: &[usize], values: &[V]);
}

/// A map that saves nothing.
pub(crate) struct Discard;

impl<V> Store<V> for Discard {
    type Handle = ();

    fn open(&self) {}

    fn save(&self, (): &(), _indices: &[usize], _values: &[V]) {}
}

/// How long a run of pages goes before it reports how far it has come, and how often it
/// reports after that.
const FIRST_REPORT: Duration = Duration::from_secs(2);
const REPORT_EVERY: Duration = Duration::from_secs(5);

/// How far a run of pages has come, reported on stderr as `pdf-goat: 3 of 40 pages done
/// after 12 s`: nothing for a run shorter than [`FIRST_REPORT`], then every [`REPORT_EVERY`]
/// until the run ends, however long one page takes.
pub struct Progress {
    done: Arc<AtomicUsize>,
    ended: Arc<(Mutex<bool>, Condvar)>,
    reporter: Option<thread::JoinHandle<()>>,
}

impl Progress {
    /// Starts reporting a run of `total` pages.
    pub fn start(total: usize) -> Progress {
        let done = Arc::new(AtomicUsize::new(0));
        let ended = Arc::new((Mutex::new(false), Condvar::new()));
        let started = Instant::now();
        let reporter = {
            let (done, ended) = (Arc::clone(&done), Arc::clone(&ended));
            // A run whose reporter cannot start still runs; it only goes unreported.
            thread::Builder::new()
                .spawn(move || {
                    let (lock, wake) = &*ended;
                    let mut over = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    let mut wait = FIRST_REPORT;
                    loop {
                        over = wake
                            .wait_timeout_while(over, wait, |over| !*over)
                            .unwrap_or_else(PoisonError::into_inner)
                            .0;
                        if *over {
                            break;
                        }
                        eprintln!(
                            "pdf-goat: {} of {total} pages done after {} s",
                            done.load(Ordering::Relaxed),
                            started.elapsed().as_secs()
                        );
                        wait = REPORT_EVERY;
                    }
                })
                .ok()
        };
        Progress {
            done,
            ended,
            reporter,
        }
    }

    /// Counts one more page done.
    pub fn page_done(&self) {
        self.done.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        let (lock, wake) = &*self.ended;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
        wake.notify_all();
        if let Some(reporter) = self.reporter.take() {
            let _ = reporter.join();
        }
    }
}

/// `map_pages(doc, src, task, indices)`: every index's value, in the order given.
pub fn map_pages<T: PageTask>(
    task: &T,
    doc: &mut T::Doc,
    indices: &[usize],
    tuning: &PoolTuning,
) -> Result<Vec<T::Value>, GoatError> {
    map_with_store(task, doc, indices, tuning, &Discard, &())
}

/// [`map_pages`] over a document that is already open: `reader` makes a thread's own handle
/// over it, and `page` computes one page with that handle.
pub fn map_open<R, V: Send>(
    indices: &[usize],
    tuning: &PoolTuning,
    reader: impl Fn() -> R + Sync,
    page: impl Fn(&R, usize) -> Result<V, GoatError> + Sync,
) -> Result<Vec<V>, GoatError> {
    struct Open<F, G>(F, G);
    impl<R, V: Send, F, G> PageTask for Open<F, G>
    where
        F: Fn() -> R + Sync,
        G: Fn(&R, usize) -> Result<V, GoatError> + Sync,
    {
        type Doc = R;
        type Value = V;

        fn open(&self) -> Result<R, GoatError> {
            Ok(self.0())
        }

        fn page(&self, doc: &mut R, index: usize) -> Result<V, GoatError> {
            self.1(doc, index)
        }
    }
    let mut own = reader();
    map_pages(&Open(reader, page), &mut own, indices, tuning)
}

pub(crate) fn map_with_store<T: PageTask, S: Store<T::Value>>(
    task: &T,
    doc: &mut T::Doc,
    indices: &[usize],
    tuning: &PoolTuning,
    store: &S,
    handle: &S::Handle,
) -> Result<Vec<T::Value>, GoatError> {
    let started = Instant::now();
    let progress = Progress::start(indices.len());
    // Work known to be slow does not wait for a page to show it.
    if tuning.switch_now(indices.len(), started) {
        return map_in_pool(task, doc, indices, tuning, store, handle, &progress);
    }
    let mut values = Vec::with_capacity(indices.len());
    for (position, &index) in indices.iter().enumerate() {
        values.push(task.page(doc, index)?);
        progress.page_done();
        if tuning.switch_now(indices.len() - position - 1, started) {
            store.save(handle, &indices[..=position], &values);
            let rest = &indices[position + 1..];
            values.extend(map_in_pool(
                task, doc, rest, tuning, store, handle, &progress,
            )?);
            return Ok(values);
        }
    }
    store.save(handle, indices, &values);
    Ok(values)
}

/// `_map_in_pool`: `indices` across worker threads, results in order.
fn map_in_pool<T: PageTask, S: Store<T::Value>>(
    task: &T,
    doc: &mut T::Doc,
    indices: &[usize],
    tuning: &PoolTuning,
    store: &S,
    handle: &S::Handle,
    progress: &Progress,
) -> Result<Vec<T::Value>, GoatError> {
    if indices.is_empty() {
        return Ok(Vec::new());
    }
    let workers = tuning.max_workers.min(indices.len());
    // Sixteen chunks per worker: page cost varies a lot for rendering, and coarse chunks
    // leave the last worker alone with the heaviest pages.
    let slices = workers * 16;
    let edges: Vec<usize> = (0..=slices)
        .map(|slice| indices.len() * slice / slices)
        .collect();
    let chunks: Vec<&[usize]> = edges
        .windows(2)
        .filter(|pair| pair[0] < pair[1])
        .map(|pair| &indices[pair[0]..pair[1]])
        .collect();
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let mut slots: Vec<Option<Result<Vec<T::Value>, GoatError>>> =
        chunks.iter().map(|_| None).collect();
    thread::scope(|scope| {
        let mut running = Vec::with_capacity(workers);
        // Workers get the stack of the thread that started them, so a document nests as deep on
        // any of them as it does on that thread.
        let stack = pdf_host::stack::size();
        for _ in 0..workers {
            let spawned = thread::Builder::new()
                .stack_size(stack)
                .spawn_scoped(scope, || work(task, store, &chunks, &next, &stop, progress));
            // A thread the host cannot start leaves its chunks to the others.
            if let Ok(worker) = spawned {
                running.push(worker);
            }
        }
        for worker in running {
            match worker.join() {
                Ok(done) => {
                    for (chunk, result) in done {
                        slots[chunk] = Some(result);
                    }
                }
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
    });
    let mut values = Vec::with_capacity(indices.len());
    let mut announced = false;
    for (slot, chunk) in slots.into_iter().zip(&chunks) {
        match slot {
            Some(result) => values.extend(result?),
            None => {
                // Chunks are claimed in order and a claimed chunk always finishes, so an
                // unclaimed chunk before any failure means no worker could run.
                if !announced {
                    eprintln!("pdf-goat: worker pool unavailable; finishing in one process");
                    announced = true;
                }
                let computed = run_chunk(task, doc, chunk, progress)?;
                store.save(handle, chunk, &computed);
                values.extend(computed);
            }
        }
    }
    Ok(values)
}

/// Finished chunks, each with its position in the claim order.
type ChunkResults<V> = Vec<(usize, Result<Vec<V>, GoatError>)>;

/// One worker thread: claims chunks in order until none remain or one has failed.
fn work<T: PageTask, S: Store<T::Value>>(
    task: &T,
    store: &S,
    chunks: &[&[usize]],
    next: &AtomicUsize,
    stop: &AtomicBool,
    progress: &Progress,
) -> ChunkResults<T::Value> {
    let mut done = Vec::new();
    // A worker that cannot open its own handle leaves its chunks to the others.
    let Ok(mut doc) = task.open() else {
        return done;
    };
    let handle = store.open();
    while !stop.load(Ordering::Acquire) {
        let claimed = next.fetch_add(1, Ordering::AcqRel);
        let Some(chunk) = chunks.get(claimed) else {
            break;
        };
        let result = run_chunk(task, &mut doc, chunk, progress);
        match &result {
            Ok(values) => store.save(&handle, chunk, values),
            Err(_) => stop.store(true, Ordering::Release),
        }
        done.push((claimed, result));
    }
    done
}

fn run_chunk<T: PageTask>(
    task: &T,
    doc: &mut T::Doc,
    chunk: &[usize],
    progress: &Progress,
) -> Result<Vec<T::Value>, GoatError> {
    chunk
        .iter()
        .map(|&index| {
            let value = task.page(doc, index);
            progress.page_done();
            value
        })
        .collect()
}
