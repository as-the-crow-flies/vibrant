use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::VecDeque,
    fmt::Display,
    ops::Deref,
    rc::{Rc, Weak},
    time::Duration,
};

use web_time::Instant;

/// A value built on first use. A frame checks [`Lazy::ready`] first, which
/// queues it for [`step`] instead, so it compiles behind the progress bar.
pub struct Lazy<T>(Rc<Inner<T>>);

struct Inner<T> {
    label: String,
    value: OnceCell<T>,
    build: Cell<Option<Box<dyn FnOnce() -> T>>>,
    queued: Cell<bool>,
}

impl<T: 'static> Lazy<T> {
    /// Logs how long `build` took at debug level.
    pub fn new(label: impl Display + 'static, build: impl FnOnce() -> T + 'static) -> Self {
        let inner = Rc::new(Inner {
            label: label.to_string(),
            value: OnceCell::new(),
            build: Cell::new(Some(Box::new(build))),
            queued: Cell::new(false),
        });
        let weak: Weak<dyn Force> = Rc::downgrade(&inner) as Weak<Inner<T>>;
        ALL.with_borrow_mut(|all| all.push(weak));
        Self(inner)
    }

    /// Whether it is built; if not, queues it for [`step`].
    pub fn ready(&self) -> bool {
        let weak: Weak<dyn Force> = Rc::downgrade(&self.0) as Weak<Inner<T>>;
        enqueue(weak);
        self.0.value.get().is_some()
    }
}

impl<T> Inner<T> {
    fn get(&self) -> &T {
        self.value.get_or_init(|| {
            let build = self.build.take().expect("built once");
            let start = Instant::now();
            let value = build();
            let elapsed = start.elapsed();
            log::debug!("{}: {:.1} ms", self.label, elapsed.as_secs_f64() * 1000.0);
            BUILDS.with_borrow_mut(|builds| builds.push((self.label.clone(), elapsed)));
            value
        })
    }
}

impl<T> Deref for Lazy<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.0.get()
    }
}

/// Whether every one of `lazies` is built, queueing the rest (all of them,
/// not just up to the first).
pub fn ready(lazies: &[&dyn Ready]) -> bool {
    lazies.iter().filter(|lazy| !lazy.ready()).count() == 0
}

pub trait Ready {
    fn ready(&self) -> bool;
}

impl<T: 'static> Ready for Lazy<T> {
    fn ready(&self) -> bool {
        Lazy::ready(self)
    }
}

trait Force {
    fn force(&self);
    /// Whether it still has to be queued, marking it queued.
    fn claim(&self) -> bool;
}

impl<T> Force for Inner<T> {
    fn force(&self) {
        self.get();
    }

    fn claim(&self) -> bool {
        self.value.get().is_none() && !self.queued.replace(true)
    }
}

fn enqueue(weak: Weak<dyn Force>) {
    if weak.upgrade().is_some_and(|value| value.claim()) {
        QUEUE.with_borrow_mut(|queue| {
            queue.pending.push_back(weak);
            queue.total += 1;
        });
    }
}

/// Queues every value not built yet, e.g. to compile all variants.
pub fn queue_all() {
    let all = ALL.with_borrow_mut(|all| {
        all.retain(|weak| weak.strong_count() > 0);
        all.clone()
    });
    all.into_iter().for_each(enqueue);
}

#[derive(Default)]
struct Queue {
    pending: VecDeque<Weak<dyn Force>>,
    // Queued since the queue was last empty, for progress.
    total: usize,
}

thread_local! {
    static QUEUE: RefCell<Queue> = RefCell::default();
    static ALL: RefCell<Vec<Weak<dyn Force>>> = RefCell::default();
    static BUILDS: RefCell<Vec<(String, Duration)>> = RefCell::default();
}

/// Builds the next queued value, skipping ones that were dropped.
pub fn step() {
    let next = QUEUE.with_borrow_mut(|queue| {
        let next = std::iter::from_fn(|| queue.pending.pop_front()).find_map(|weak| weak.upgrade());
        if queue.pending.is_empty() {
            queue.total = 0;
        }
        next
    });

    // Outside the borrow: building may create new lazies.
    if let Some(value) = next {
        value.force();
    }
}

pub fn pending() -> bool {
    QUEUE.with_borrow(|queue| !queue.pending.is_empty())
}

/// `(built, total)` while values are queued.
pub fn progress() -> Option<(usize, usize)> {
    QUEUE.with_borrow(|queue| {
        (!queue.pending.is_empty()).then(|| (queue.total - queue.pending.len(), queue.total))
    })
}

/// Every build since the last call, with how long it took.
pub fn take_builds() -> Vec<(String, Duration)> {
    BUILDS.take()
}
