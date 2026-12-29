//! Ordered directory walk that reads ahead on several threads.
//!
//! The consumer sees directories in the same order as a plain recursive
//! walk. Worker threads list directories it has not reached yet; what they
//! have not started it lists itself, so it never waits for idle workers.

use rsh_core::provider::filesystem::{join, list_dir, Entry};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering::*};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub type Listing = std::io::Result<Vec<Entry>>;

/// Which subdirectories are entered.
#[derive(Clone, Copy)]
pub struct Enter {
    pub hidden: bool,
    pub links: bool,
    /// Leaves out links to a directory they are in.
    pub no_loops: bool,
}
/// The link `name` in `dir` leads back to `dir` or above it.
fn leads_back(dir: &str, name: &str) -> bool {
    matches!((std::fs::canonicalize(dir), std::fs::canonicalize(join(dir, name))), (Ok(d), Ok(t)) if d.starts_with(&t))
}

impl Enter {
    pub fn ok(&self, e: &Entry) -> bool {
        e.is_dir() && (self.hidden || !e.is_hidden()) && (self.links || !e.is_link())
    }
}

const WAITING: u8 = 0;
const RUNNING: u8 = 1;
const DONE: u8 = 2;

pub struct Node {
    pub path: String,
    depth: u32,
    state: AtomicU8,
    slot: Mutex<Option<(Listing, Vec<Arc<Node>>)>>,
    ready: Condvar,
}

impl Node {
    pub fn new(path: String, depth: u32) -> Arc<Node> {
        Arc::new(Node { path, depth, state: AtomicU8::new(WAITING), slot: Mutex::new(None), ready: Condvar::new() })
    }
}

struct Pool {
    queue: Mutex<Vec<Arc<Node>>>,
    wake: Condvar,
    stop: AtomicBool,
    /// Entries listed but not consumed yet.
    backlog: AtomicUsize,
    enter: Enter,
}

/// Entries read ahead at most; keeps memory flat when the consumer is slow.
const MAX_BACKLOG: usize = 200_000;

impl Pool {
    fn list(&self, n: &Node) -> (Listing, Vec<Arc<Node>>) {
        let l = list_dir(&n.path);
        let kids = match &l {
            Ok(v) if n.depth > 0 => {
                let d = if n.depth == u32::MAX { n.depth } else { n.depth - 1 };
                v.iter().filter(|e| self.enter.ok(e) && !(self.enter.no_loops && e.is_link() && leads_back(&n.path, &e.name))).map(|e| Node::new(join(&n.path, &e.name), d)).collect()
            }
            _ => vec![],
        };
        (l, kids)
    }
    fn work(&self) {
        loop {
            let n = {
                let mut q = self.queue.lock().unwrap();
                loop {
                    if self.stop.load(Relaxed) {
                        return;
                    }
                    if self.backlog.load(Relaxed) < MAX_BACKLOG {
                        if let Some(n) = q.pop() {
                            break n;
                        }
                    }
                    q = self.wake.wait_timeout(q, Duration::from_millis(20)).unwrap().0;
                }
            };
            if n.state.compare_exchange(WAITING, RUNNING, AcqRel, Relaxed).is_err() {
                continue;
            }
            let r = self.list(&n);
            self.backlog.fetch_add(r.0.as_ref().map_or(0, |v| v.len()), Relaxed);
            self.push(&r.1);
            *n.slot.lock().unwrap() = Some(r);
            n.state.store(DONE, Release);
            n.ready.notify_all();
        }
    }
    /// The first child is taken first.
    fn push(&self, kids: &[Arc<Node>]) {
        if !kids.is_empty() {
            self.queue.lock().unwrap().extend(kids.iter().rev().cloned());
            if kids.len() > 1 { self.wake.notify_all() } else { self.wake.notify_one() }
        }
    }
}

pub struct Walker {
    pool: Arc<Pool>,
    listed: usize,
    started: bool,
    parallel: bool,
}

/// Directories listed alone before threads are worth their start-up time.
const WARM_UP: usize = 24;

impl Walker {
    pub fn new(enter: Enter, parallel: bool) -> Self {
        let pool = Arc::new(Pool { queue: Mutex::default(), wake: Condvar::new(), stop: AtomicBool::new(false), backlog: AtomicUsize::new(0), enter });
        Walker { pool, listed: 0, started: false, parallel }
    }

    /// Entries of a directory and the nodes of those below it.
    pub fn take(&mut self, n: &Arc<Node>) -> (Listing, Vec<Arc<Node>>) {
        if n.state.compare_exchange(WAITING, RUNNING, AcqRel, Acquire).is_ok() {
            let r = self.pool.list(n);
            self.listed += 1;
            if !self.started && self.parallel && self.listed > WARM_UP && r.1.len() > 1 {
                self.started = true;
                let t = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 8);
                for _ in 0..t {
                    let p = self.pool.clone();
                    // Without a thread the walk just stays sequential.
                    let _ = std::thread::Builder::new().name("dir-walk".into()).stack_size(256 << 10).spawn(move || p.work());
                }
            }
            if self.started {
                self.pool.push(&r.1);
            }
            return r;
        }
        let mut s = n.slot.lock().unwrap();
        while s.is_none() {
            s = n.ready.wait_timeout(s, Duration::from_millis(50)).unwrap().0;
        }
        let r = s.take().unwrap();
        self.pool.backlog.fetch_sub(r.0.as_ref().map_or(0, |v| v.len()), Relaxed);
        r
    }
}

impl Drop for Walker {
    fn drop(&mut self) {
        self.pool.stop.store(true, Relaxed);
        self.pool.queue.lock().unwrap().clear();
        self.pool.wake.notify_all();
    }
}
