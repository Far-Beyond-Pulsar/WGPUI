//! The background executor's worker pool and its timers.
//!
//! Workers take jobs from one locked queue per priority, in the order they were
//! queued. A job and the wake-up for it are published under the same lock, so a
//! queued job cannot be left without a worker to run it.
//!
//! Workers start when a job finds none free, up to the pool's limit, and then
//! stay: the limit is far above the number of cores so that jobs which block do
//! not starve the others, and most apps never need that many.
//!
//! A delayed job waits on one timer thread, not on a worker: pending timers cost
//! no thread, and a worker never sleeps on one.

use std::{
    cmp::Ordering,
    collections::{BinaryHeap, VecDeque},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    time::{Duration, Instant},
};

use parking_lot::{Condvar, Mutex};

/// The number of ready queues; lanes are `0..LANES`, 0 served first.
pub(crate) const LANES: usize = 3;

struct Ready<J> {
    lanes: [VecDeque<J>; LANES],
    workers: usize,
    /// Workers waiting for a job, including those woken for one but not
    /// running yet, whose job is still queued.
    idle: usize,
    stopped: bool,
}

struct Delayed<J> {
    due: Instant,
    /// Ties on `due` fire in the order they were queued.
    sequence: u64,
    lane: usize,
    job: J,
}

// Ordered so that the `BinaryHeap`'s greatest element is the one due first.
impl<J> Ord for Delayed<J> {
    fn cmp(&self, other: &Self) -> Ordering {
        (other.due, other.sequence).cmp(&(self.due, self.sequence))
    }
}

impl<J> PartialOrd for Delayed<J> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<J> PartialEq for Delayed<J> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl<J> Eq for Delayed<J> {}

struct Timers<J> {
    heap: BinaryHeap<Delayed<J>>,
    next_sequence: u64,
    stopped: bool,
}

struct Shared<J> {
    run: fn(J),
    max_workers: usize,
    ready: Mutex<Ready<J>>,
    ready_changed: Condvar,
    timers: Mutex<Timers<J>>,
    timer_waiter: TimerWaiter,
}

impl<J: Send + 'static> Shared<J> {
    fn push(self: &Arc<Self>, lane: usize, job: J) {
        let mut ready = self.ready.lock();
        ready.lanes[lane].push_back(job);
        let queued: usize = ready.lanes.iter().map(VecDeque::len).sum();
        if queued > ready.idle && ready.workers < self.max_workers {
            let shared = self.clone();
            let started = std::thread::Builder::new()
                .name(format!("ThreadPool worker {}", ready.workers))
                .spawn(move || shared.work());
            match started {
                Ok(_) => {
                    ready.workers += 1;
                    return;
                }
                // The workers there are will get to it.
                Err(error) if ready.workers > 0 => {
                    log::error!("failed to start another background worker: {error}")
                }
                Err(error) => panic!("failed to start a background worker: {error}"),
            }
        }
        // Notified with the lock held: a worker is either already waiting, and
        // is woken, or will see the job when it next takes the lock.
        self.ready_changed.notify_one();
    }

    fn work(&self) {
        loop {
            let job = {
                let mut ready = self.ready.lock();
                loop {
                    if ready.stopped {
                        return;
                    }
                    if let Some(job) = ready.lanes.iter_mut().find_map(VecDeque::pop_front) {
                        break job;
                    }
                    ready.idle += 1;
                    self.ready_changed.wait(&mut ready);
                    ready.idle -= 1;
                }
            };
            // A panicking job must not take its worker with it. The panic hook
            // has already reported it.
            if catch_unwind(AssertUnwindSafe(|| (self.run)(job))).is_err() {
                log::error!("a background job panicked; its worker keeps running");
            }
        }
    }

    fn run_timers(self: &Arc<Self>) {
        loop {
            let (due, next) = {
                let mut timers = self.timers.lock();
                if timers.stopped {
                    return;
                }
                let now = Instant::now();
                let mut due = Vec::new();
                while timers.heap.peek().is_some_and(|timer| timer.due <= now) {
                    due.extend(timers.heap.pop());
                }
                let next = timers.heap.peek().map(|timer| timer.due - now);
                (due, next)
            };
            if due.is_empty() {
                // A timer queued since the lock was released has already
                // signalled the waiter, so this returns at once.
                self.timer_waiter.wait(next);
            } else {
                for timer in due {
                    self.push(timer.lane, timer.job);
                }
            }
        }
    }
}

pub(crate) struct ThreadPool<J: Send + 'static> {
    shared: Arc<Shared<J>>,
}

impl<J: Send + 'static> ThreadPool<J> {
    /// A pool of up to `max_workers` workers; `run` runs a job.
    pub(crate) fn new(max_workers: usize, run: fn(J)) -> Self {
        let shared = Arc::new(Shared {
            run,
            max_workers: max_workers.max(1),
            ready: Mutex::new(Ready {
                lanes: std::array::from_fn(|_| VecDeque::new()),
                workers: 0,
                idle: 0,
                stopped: false,
            }),
            ready_changed: Condvar::new(),
            timers: Mutex::new(Timers {
                heap: BinaryHeap::new(),
                next_sequence: 0,
                stopped: false,
            }),
            timer_waiter: TimerWaiter::new(),
        });

        let timer_shared = shared.clone();
        std::thread::Builder::new()
            .name("ThreadPool timer".to_string())
            .spawn(move || timer_shared.run_timers())
            .expect("failed to start the background timer thread");

        Self { shared }
    }

    /// Runs `job` on a worker. `lane` is below [`LANES`].
    pub(crate) fn queue(&self, lane: usize, job: J) {
        self.shared.push(lane, job);
    }

    /// Runs `job` on a worker once `delay` has passed.
    pub(crate) fn queue_delayed(&self, lane: usize, delay: Duration, job: J) {
        let due = Instant::now() + delay;
        let is_next = {
            let mut timers = self.shared.timers.lock();
            let sequence = timers.next_sequence;
            timers.next_sequence += 1;
            let is_next = timers.heap.peek().is_none_or(|first| due < first.due);
            timers.heap.push(Delayed {
                due,
                sequence,
                lane,
                job,
            });
            is_next
        };
        if is_next {
            self.shared.timer_waiter.wake();
        }
    }
}

impl<J: Send + 'static> Drop for ThreadPool<J> {
    /// Tells the threads to exit. It does not wait for them, and a job still
    /// queued is not run.
    fn drop(&mut self) {
        self.shared.ready.lock().stopped = true;
        self.shared.ready_changed.notify_all();
        self.shared.timers.lock().stopped = true;
        self.shared.timer_waiter.wake();
    }
}

/// An interruptible wait for the timer thread.
///
/// Windows rounds an ordinary timed wait up to its system tick (about 15.6 ms),
/// which would stretch a 16 ms timer to 31 ms, so the wait is on a
/// high-resolution waitable timer and an event.
#[cfg(target_os = "windows")]
struct TimerWaiter {
    wake: std::os::windows::io::OwnedHandle,
    timer: std::os::windows::io::OwnedHandle,
}

#[cfg(target_os = "windows")]
impl TimerWaiter {
    fn new() -> Self {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows::Win32::System::Threading::{
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW,
            TIMER_ALL_ACCESS,
        };
        use windows::core::PCWSTR;

        // SAFETY: both calls create unnamed handles that nothing else owns.
        unsafe {
            let wake = CreateEventW(None, false, false, PCWSTR::null())
                .expect("failed to create the timer thread's wake event");
            // High-resolution timers need Windows 10 1803; older systems get an
            // ordinary one.
            let timer = CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .or_else(|_| CreateWaitableTimerExW(None, PCWSTR::null(), 0, TIMER_ALL_ACCESS.0))
            .expect("failed to create the timer thread's waitable timer");
            Self {
                wake: OwnedHandle::from_raw_handle(wake.0),
                timer: OwnedHandle::from_raw_handle(timer.0),
            }
        }
    }

    /// Returns after `timeout`, or sooner if [`Self::wake`] was called since the
    /// last return. `None` waits for a wake.
    fn wait(&self, timeout: Option<Duration>) {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::Threading::{
            INFINITE, SetWaitableTimer, WaitForMultipleObjects, WaitForSingleObject,
        };

        let wake = HANDLE(self.wake.as_raw_handle());
        let timer = HANDLE(self.timer.as_raw_handle());
        // SAFETY: both handles are live for as long as `self`.
        unsafe {
            let Some(timeout) = timeout else {
                WaitForSingleObject(wake, INFINITE);
                return;
            };
            // Negative means relative, in units of 100 ns.
            let ticks = (timeout.as_nanos() / 100).clamp(1, i64::MAX as u128) as i64;
            if SetWaitableTimer(timer, &-ticks, 0, None, None, false).is_ok() {
                WaitForMultipleObjects(&[wake, timer], false, INFINITE);
            } else {
                let millis = timeout.as_millis().clamp(1, u128::from(INFINITE - 1)) as u32;
                WaitForSingleObject(wake, millis);
            }
        }
    }

    fn wake(&self) {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::Threading::SetEvent;

        // SAFETY: the handle is live for as long as `self`.
        if let Err(error) = unsafe { SetEvent(HANDLE(self.wake.as_raw_handle())) } {
            log::error!("failed to wake the timer thread: {error}");
        }
    }
}

/// An interruptible wait for the timer thread.
#[cfg(not(target_os = "windows"))]
struct TimerWaiter {
    woken: Mutex<bool>,
    changed: Condvar,
}

#[cfg(not(target_os = "windows"))]
impl TimerWaiter {
    fn new() -> Self {
        Self {
            woken: Mutex::new(false),
            changed: Condvar::new(),
        }
    }

    /// Returns after `timeout`, or sooner if [`Self::wake`] was called since the
    /// last return. `None` waits for a wake.
    fn wait(&self, timeout: Option<Duration>) {
        let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
        let mut woken = self.woken.lock();
        while !*woken {
            match deadline {
                Some(deadline) => {
                    if self.changed.wait_until(&mut woken, deadline).timed_out() {
                        break;
                    }
                }
                None => self.changed.wait(&mut woken),
            }
        }
        *woken = false;
    }

    fn wake(&self) {
        *self.woken.lock() = true;
        self.changed.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    type Job = Box<dyn FnOnce() + Send>;

    fn pool(workers: usize) -> ThreadPool<Job> {
        ThreadPool::new(workers, |job: Job| job())
    }

    const PATIENCE: Duration = Duration::from_secs(20);

    #[test]
    fn workers_start_only_for_jobs_that_find_none_free() {
        let pool = pool(3);
        let workers = || pool.shared.ready.lock().workers;
        assert_eq!(workers(), 0);

        // One job at a time needs one worker.
        let (done, finished) = mpsc::channel();
        for _ in 0..20 {
            let done = done.clone();
            pool.queue(0, Box::new(move || done.send(()).unwrap()));
            finished.recv_timeout(PATIENCE).unwrap();
            let start = Instant::now();
            while pool.shared.ready.lock().idle == 0 {
                assert!(start.elapsed() < PATIENCE, "the worker never became free");
                std::thread::yield_now();
            }
        }
        assert_eq!(workers(), 1);

        // Jobs that block get a worker each, up to the limit.
        let (release, held) = mpsc::channel::<()>();
        let held = Arc::new(Mutex::new(held));
        for _ in 0..8 {
            let (held, done) = (held.clone(), done.clone());
            pool.queue(0, Box::new(move || {
                held.lock().recv().unwrap();
                done.send(()).unwrap();
            }));
        }
        assert_eq!(workers(), 3);
        for _ in 0..8 {
            release.send(()).unwrap();
            finished.recv_timeout(PATIENCE).unwrap();
        }
        assert_eq!(workers(), 3);
    }

    #[test]
    fn every_job_runs_while_many_threads_queue_and_delay() {
        const PRODUCERS: usize = 8;
        const JOBS: usize = 2_000;
        let pool = Arc::new(pool(4));
        let (done, finished) = mpsc::channel();
        let producers: Vec<_> = (0..PRODUCERS)
            .map(|_| {
                let pool = pool.clone();
                let done = done.clone();
                std::thread::spawn(move || {
                    for index in 0..JOBS {
                        let done = done.clone();
                        let job: Job = Box::new(move || done.send(()).unwrap());
                        if index % 4 == 0 {
                            let delay = Duration::from_micros((index % 3_000) as u64);
                            pool.queue_delayed(index % LANES, delay, job);
                        } else {
                            pool.queue(index % LANES, job);
                        }
                    }
                })
            })
            .collect();
        for producer in producers {
            producer.join().unwrap();
        }
        for count in 0..PRODUCERS * JOBS {
            finished
                .recv_timeout(PATIENCE)
                .unwrap_or_else(|_| panic!("a job was never run after {count} ran"));
        }
    }

    /// A single job at a time is where a lost wake-up strands it: nothing queued
    /// later rescues it.
    #[test]
    fn a_chain_of_short_timers_never_stalls() {
        let pool = pool(4);
        let (done, finished) = mpsc::channel();
        for _ in 0..2_000 {
            let done = done.clone();
            pool.queue_delayed(2, Duration::from_micros(100), Box::new(move || {
                done.send(()).unwrap()
            }));
            finished.recv_timeout(PATIENCE).expect("the timer fired");
        }
    }

    #[test]
    fn pending_timers_do_not_occupy_workers() {
        let pool = pool(1);
        for _ in 0..64 {
            pool.queue_delayed(2, Duration::from_secs(600), Box::new(|| {}));
        }
        let (done, finished) = mpsc::channel();
        pool.queue(2, Box::new(move || done.send(()).unwrap()));
        finished.recv_timeout(PATIENCE).expect("the worker was free");
    }

    #[test]
    fn an_earlier_timer_interrupts_the_wait_for_a_later_one() {
        let pool = pool(1);
        pool.queue_delayed(2, Duration::from_secs(600), Box::new(|| {}));
        // Long enough for the timer thread to be waiting on the one above.
        std::thread::sleep(Duration::from_millis(50));
        let (done, finished) = mpsc::channel();
        let start = Instant::now();
        let delay = Duration::from_millis(30);
        pool.queue_delayed(2, delay, Box::new(move || done.send(()).unwrap()));
        finished.recv_timeout(PATIENCE).expect("the timer fired");
        assert!(start.elapsed() >= delay, "a timer fired early");
    }

    #[test]
    fn jobs_run_by_priority_then_in_queue_order() {
        let pool = pool(1);
        let (release, held) = mpsc::channel::<()>();
        let (started, start) = mpsc::channel();
        pool.queue(0, Box::new(move || {
            started.send(()).unwrap();
            held.recv().unwrap();
        }));
        start.recv_timeout(PATIENCE).unwrap();
        let (ran, order) = mpsc::channel();
        for (lane, name) in [(2, "low"), (1, "medium"), (0, "high 1"), (0, "high 2")] {
            let ran = ran.clone();
            pool.queue(lane, Box::new(move || ran.send(name).unwrap()));
        }
        release.send(()).unwrap();
        let names: Vec<_> = (0..4)
            .map(|_| order.recv_timeout(PATIENCE).unwrap())
            .collect();
        assert_eq!(names, ["high 1", "high 2", "medium", "low"]);
    }

    #[test]
    fn a_panicking_job_leaves_its_worker_running() {
        let pool = pool(1);
        pool.queue(0, Box::new(|| panic!("expected by this test")));
        let (done, finished) = mpsc::channel();
        pool.queue(0, Box::new(move || done.send(()).unwrap()));
        finished.recv_timeout(PATIENCE).expect("the worker survived");
    }
}
