//! Edits that depend on the disk or on another process. Each reads from top to
//! bottom, but where it used to wait it now lets the window go on. `settle`
//! continues it whenever a write has finished.
//!
//! They run one at a time, in the order in which the user asked for them, for
//! all windows. All the waiting of one of them has a single limit. What it still
//! holds by then is released when it is dropped, so that no path can forget it.
use super::{Answer, Edit, Failure, Progress, Shared, State, expired};
use crate::{
    series::{PreferenceEdit, Series, SettingsLock},
    state_file::{STALL_LIMIT, event_count, stall_deadline, wait_for_event},
};
use std::{
    future::{Future, poll_fn},
    io,
    pin::Pin,
    rc::{Rc, Weak},
    sync::Arc,
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

/// What an operation changes, so that a window can hold the controls for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    /// The marks of a series, by its key.
    Range(String),
    /// Whether a folder is a series, by its key.
    Mode(String),
    /// The answer about the progress of another folder, by the key of the
    /// series that it is for.
    Former(String),
    /// The whole history.
    History,
    /// The value to show if the dialog is opened again before the edit runs.
    Ending(String, Option<u32>),
    Settings,
}

pub(super) struct Operation {
    target: Target,
    until: Option<Instant>,
    run: Pin<Box<dyn Future<Output = Done>>>,
    clearing: Option<Clearing>,
}

/// The range as it was when clicked. Another window can have a different list
/// for the same folder, so an episode is identified by its key.
struct Clearing {
    series: Arc<Series>,
    last: usize,
    waiting: Vec<async_channel::Sender<()>>,
}

/// Tells whoever asked for it. It runs without a borrow, so it may start
/// another operation, open a video or close the window.
type Done = Box<dyn FnOnce()>;

/// What a running operation has to work with. It never keeps a borrow or the
/// progress itself across a pause.
#[derive(Clone)]
pub(super) struct Task {
    shared: Weak<Shared>,
    until: Option<Instant>,
}

impl Task {
    pub fn with<T>(&self, act: impl FnOnce(&mut State) -> T) -> T {
        // Only the methods of `Progress` continue an operation.
        let shared = self.shared.upgrade().expect("the progress is in use");
        act(&mut shared.state.borrow_mut())
    }

    /// Pauses until there is an answer. None if there is none by the limit.
    pub async fn wait<T>(&self, mut answer: impl FnMut(&mut State) -> Option<T>) -> Option<T> {
        poll_fn(|_| match self.with(&mut answer) {
            Some(answer) => Poll::Ready(Some(answer)),
            None if expired(self.until) => Poll::Ready(None),
            None => Poll::Pending,
        })
        .await
    }

    /// Makes an edit as soon as `ready` agrees and no other process has the
    /// settings. Nothing can happen between that and the edit, so it sees
    /// exactly what `ready` has checked.
    pub async fn edit<T>(
        &self,
        mut ready: impl FnMut(&mut State) -> io::Result<bool>,
        mut edit: impl FnMut(&mut State) -> io::Result<T>,
    ) -> io::Result<T> {
        let mut lock: Option<SettingsLock> = None;
        loop {
            let checked = self.wait(|state| match ready(state) {
                Ok(true) => Some(Ok(())),
                // Another process need not wait for our saves as well.
                Ok(false) => {
                    drop(lock.take());
                    None
                }
                Err(error) => Some(Err(error)),
            });
            checked.await.ok_or(io::ErrorKind::TimedOut)??;
            match self.with(&mut edit) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => return result,
            }
            let request = SettingsLock::request()?;
            let answer = self.wait(|_| request.answer()).await;
            answer.ok_or(io::ErrorKind::TimedOut)??;
            lock = Some(request);
        }
    }

    /// Pauses until the edit is on disk. If the disk does not answer in time,
    /// `take_back` goes to the writer behind the edit, so that in the end the
    /// file matches the error that this returns.
    pub async fn confirm(
        &self,
        what: Edit,
        edit: PreferenceEdit,
        take_back: impl FnOnce(&mut State) -> io::Result<PreferenceEdit>,
    ) -> io::Result<()> {
        let answer = Answer::default();
        self.with(|state| state.edits.push_awaited(what.clone(), edit, &answer));
        if let Some(result) = self.wait(|_| answer.take()).await {
            return result;
        }
        self.with(|state| {
            state.edits.forget(&answer);
            let restored = take_back(state);
            state.edits.track(what, restored.map(Some));
        });
        Err(io::ErrorKind::TimedOut.into())
    }
}

impl Operation {
    pub(super) fn clearing(&mut self, series: &Arc<Series>, last: usize) {
        self.clearing = Some(Clearing {
            series: Arc::clone(series),
            last,
            waiting: Vec::new(),
        });
    }

    /// Gives it back if it has to wait.
    fn go_on(mut self) -> Option<Self> {
        // It is asked again after every event, so it needs no waker.
        let context = &mut Context::from_waker(Waker::noop());
        let Poll::Ready(done) = self.run.as_mut().poll(context) else {
            return Some(self);
        };
        // Its controls work again by the time anybody hears of it.
        drop(self);
        done();
        None
    }
}

impl Progress {
    /// For the rest of something that can no longer be called off. It has no
    /// limit and nothing waits for it.
    pub(super) fn go_on<T: 'static, F: Future<Output = T> + 'static>(
        &self,
        target: Target,
        run: impl FnOnce(Task) -> F,
        done: impl FnOnce(T) + 'static,
    ) {
        let operation = self.operation(target, None, run, done);
        self.0.late.borrow_mut().push(operation);
    }

    pub(super) fn operation<T: 'static, F: Future<Output = T> + 'static>(
        &self,
        target: Target,
        until: Option<Instant>,
        run: impl FnOnce(Task) -> F,
        done: impl FnOnce(T) + 'static,
    ) -> Operation {
        let shared = Rc::downgrade(&self.0);
        let run = run(Task { shared, until });
        let run = Box::pin(async move {
            let result = run.await;
            Box::new(move || done(result)) as Done
        });
        Operation {
            target,
            until,
            run,
            clearing: None,
        }
    }

    /// Runs it at once as far as it gets. Without anything to wait for, `done`
    /// has been called when this returns.
    pub(super) fn start<T: 'static, F: Future<Output = T> + 'static>(
        &self,
        target: Target,
        run: impl FnOnce(Task) -> F,
        done: impl FnOnce(T) + 'static,
    ) {
        let operation = self.operation(target, stall_deadline(), run, done);
        self.enqueue(operation);
    }

    pub(super) fn enqueue(&self, operation: Operation) {
        self.0.operations.borrow_mut().push_back(operation);
        // A save can be on disk without anybody having looked yet.
        self.settle_writes(Some(Instant::now()));
        self.advance();
        if !self.0.operations.borrow().is_empty() {
            // Nothing else may happen by then.
            (self.0.wake_after)(STALL_LIMIT);
        }
    }

    /// Include a pending reset to the default, even when the file still has
    /// an explicit value. Only a newly opened dialog sees a newer choice.
    pub fn ending_seconds(&self, series: &crate::series::Series) -> Option<u32> {
        for operation in self.0.operations.borrow().iter().rev() {
            if let Target::Ending(key, seconds) = &operation.target
                && key == series.key()
            {
                return *seconds;
            }
        }
        series.ending_seconds()
    }

    /// Whether the controls for this have to wait.
    pub fn is_changing(&self, target: &Target) -> bool {
        let (operations, late) = (self.0.operations.borrow(), self.0.late.borrow());
        let mut all = operations.iter().chain(late.iter());
        all.any(|other| other.target == *target)
    }

    /// Wait before choosing where to start this episode. Dropping the operation
    /// wakes every opener on success, failure or timeout. All of them read the
    /// result from the same place as an ordinary open.
    pub fn pending_clear(&self, key: &str) -> Option<async_channel::Receiver<()>> {
        let mut operations = self.0.operations.borrow_mut();
        let clearing = operations
            .iter_mut()
            .rev()
            .filter_map(|operation| operation.clearing.as_mut())
            .find(|clear| clear.series.keys()[..=clear.last].iter().any(|k| k == key))?;
        let (done, wait) = async_channel::bounded(1);
        clearing.waiting.push(done);
        Some(wait)
    }

    pub(super) fn is_waiting(&self) -> bool {
        !self.0.operations.borrow().is_empty()
    }

    /// Goes on with the first one, and with the next ones once it is through.
    pub(super) fn advance(&self) {
        for operation in self.0.late.take() {
            if let Some(operation) = operation.go_on() {
                self.0.late.borrow_mut().push(operation);
            }
        }
        loop {
            let first = self.0.operations.borrow_mut().pop_front();
            let Some(operation) = first else { return };
            if let Some(operation) = operation.go_on() {
                self.0.operations.borrow_mut().push_front(operation);
                return;
            }
        }
    }

    /// Collects finished writes and continues the operations that waited for
    /// them. Waits for all of it, but no longer than `until`. Returns false if
    /// some is left.
    pub fn settle(&self, until: Option<Instant>) -> bool {
        loop {
            let seen = event_count();
            if !self.is_waiting() {
                let settled = self.settle_writes(until);
                // Whoever hears of a late one can start something else.
                self.advance();
                if !self.is_waiting() {
                    return settled;
                }
            }
            self.settle_writes(Some(Instant::now()));
            self.advance();
            if !self.is_waiting() {
                continue;
            }
            if expired(until) {
                return false;
            }
            // An operation also has to hear that its own time is up.
            let limit = self.0.operations.borrow().front().and_then(|o| o.until);
            let soon = Instant::now() + Duration::from_millis(1);
            let limit = limit.map(|limit| limit.max(soon));
            wait_for_event(seen, limit.into_iter().chain(until).min());
        }
    }
}

impl State {
    pub(super) fn fail(&mut self, what: Edit, error: io::Error) {
        let failure = Failure::Preference(what, error);
        self.edits.failures.push(failure);
    }
}
