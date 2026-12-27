//! What the windows have played and what counts as watched. All of them share
//! one history.
//!
//! The order of the writes lives here. A completion is saved before the
//! position that earned it is replaced, and a rewatch is settled only once the
//! position it refers to is on disk. The windows say what is playing and show
//! what failed.
//!
//! An edit counts as soon as it is made. The folder writer saves it on a
//! thread. Collecting the results rolls back and reports failed edits.
//!
//! Whoever shows watched marks reads them again after `marks_changed`, so that
//! callers need not know who that is.
use crate::{
    history::{Completion, CopyWrite, History, Moved, PlaybackPosition, Receipt},
    series::{self, Added, Former, Marked, PreferenceEdit, Series, Viewing, WatchedChange},
    state_file::{exit_deadline, on_write_finished},
};
use std::{
    cell::{Ref, RefCell},
    cmp::Reverse,
    collections::{HashMap, VecDeque},
    io,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, PoisonError},
    time::{Duration, Instant},
};

mod operations;
pub(crate) use operations::Target;
use operations::{Operation, Task};

#[derive(Clone)]
pub(crate) struct Progress(Rc<Shared>);

/// Nothing here calls out while it is borrowed, except for `marks_changed`.
struct Shared {
    state: RefCell<State>,
    /// The first one is running and the others wait for it.
    operations: RefCell<VecDeque<Operation>>,
    /// Those that took too long but could no longer be called off. The others
    /// do not wait for them.
    late: RefCell<Vec<Operation>>,
    /// Has to call `settle` after that time.
    wake_after: fn(Duration),
}

struct State {
    history: History,
    edits: Edits,
    /// Saves and pauses after the request, while their history key is undecided.
    turning_off: HashMap<String, Vec<AfterMode>>,
}

enum AfterMode {
    Save(Viewed),
    Checkpoint(String, PlaybackPosition, Instant),
}

/// Preference edits on their way to the disk, and everything that failed.
struct Edits {
    /// Called while the state is borrowed, so it must not read the marks yet.
    marks_changed: fn(),
    pending: Vec<Pending>,
    failures: Vec<Failure>,
    /// Marks from playback whose write failed. The next save tries again, and
    /// recovery keeps them for the next session.
    owed: Vec<Completion>,
    /// Recovery does not know about `owed` yet.
    owed_changed: bool,
}

struct Pending {
    /// None for an edit whose failure the user has been told about, or need not
    /// be told about.
    what: Option<Edit>,
    edit: PreferenceEdit,
    /// What this saves of marks from playback.
    completions: Vec<Completion>,
    /// Earlier completions covered by an Undo. Retire them only if it saves.
    undone: Vec<Completion>,
    /// An operation waits for the result and reports it.
    awaited: Option<Answer>,
}

/// The result of an edit, once it has been collected.
#[derive(Clone, Default)]
struct Answer(Rc<RefCell<Option<io::Result<()>>>>);

impl Answer {
    fn take(&self) -> Option<io::Result<()>> {
        self.0.borrow_mut().take()
    }
}

/// Failures of these saves are reported by whoever holds this.
struct Quiet(Vec<Receipt>);

impl Quiet {
    fn new(saves: Vec<Receipt>) -> Self {
        saves.iter().for_each(|save| save.set_quiet(true));
        Self(saves)
    }
}

impl Drop for Quiet {
    fn drop(&mut self) {
        self.0.iter().for_each(|save| save.set_quiet(false));
    }
}

/// What an edit of the preferences was for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Edit {
    /// Marks that follow from playback.
    Watched,
    /// One checkbox, with the title of its episode.
    Episode(String),
    Range,
    Ending,
    SeriesMode,
    /// The progress of another folder.
    Former,
    /// The wish not to be asked about it again.
    DeclineFormer,
}

/// Something the user has to hear about. See `Progress::take_failures`.
#[derive(Debug)]
pub(crate) enum Failure {
    History(io::Error),
    Recovery(io::Error),
    /// The progress of the last session.
    LostRecovery(io::Error),
    Preference(Edit, io::Error),
}

/// One window's confirmed place in a video.
pub(crate) struct Viewed {
    /// Browsing has a key of its own, see `History::browsing_key`.
    pub key: String,
    /// The folder whose mode can change this key, even for an unnumbered
    /// video. A browsing key stays the same across mode changes.
    pub folder: Option<String>,
    pub saved: PlaybackPosition,
    pub activity: Option<Instant>,
    /// None while browsing, which never marks an episode.
    pub series: Option<Arc<Series>>,
    pub viewing: Option<Viewing>,
}

#[derive(Debug)]
pub(crate) enum TurnOffError {
    /// The places in the open videos are not on disk.
    Position,
    Preference(io::Error),
}

/// Saving an older copy first could permanently mark an episode watched
/// before the more recent rewind is saved.
pub(crate) fn newest_first<T>(items: &mut [T], activity: impl Fn(&T) -> Option<Instant>) {
    items.sort_by_key(|item| Reverse(activity(item)));
}

fn expired(until: Option<Instant>) -> bool {
    until.is_some_and(|until| Instant::now() >= until)
}

/// How it stands with a new history when the time is up.
enum Started {
    Known(io::Result<Option<PathBuf>>),
    /// The damaged file is just being replaced. That can still fail.
    Late(Receipt, Moved),
}

impl Progress {
    /// `finished` runs on the writing thread when `settle` has something to
    /// collect. `marks_changed` runs on this one when watched marks may differ
    /// from before. It must put off reading them until the caller is done.
    /// `wake_after` has to see to it that `settle` is called after that time.
    pub fn start_session(finished: fn(), marks_changed: fn(), wake_after: fn(Duration)) -> Self {
        on_write_finished(finished);
        Self::with_wake_up(History::start_session(), marks_changed, wake_after)
    }

    fn with_wake_up(history: History, marks_changed: fn(), wake_after: fn(Duration)) -> Self {
        let mut state = State {
            history,
            turning_off: HashMap::new(),
            edits: Edits {
                marks_changed,
                pending: Vec::new(),
                failures: Vec::new(),
                owed: Vec::new(),
                owed_changed: false,
            },
        };
        state.take_over_owed();
        Self(Rc::new(Shared {
            state: RefCell::new(state),
            operations: RefCell::default(),
            late: RefCell::default(),
            wake_after,
        }))
    }

    pub fn history(&self) -> Ref<'_, History> {
        Ref::map(self.0.state.borrow(), |state| &state.history)
    }

    /// Includes writes that failed after the call that started them returned.
    pub fn take_failures(&self) -> Vec<Failure> {
        let state = &mut *self.0.state.borrow_mut();
        let mut failures = std::mem::take(&mut state.edits.failures);
        let undone = state.take_undone_saves().into_iter();
        failures.extend(undone.map(Failure::History));
        let lost = state.history.take_recovery_lost();
        failures.extend(lost.map(Failure::LostRecovery));
        failures.extend(state.history.take_recovery_error().map(Failure::Recovery));
        failures
    }

    /// True once after the history has reached the disk.
    pub fn take_history_saved(&self) -> bool {
        self.0.state.borrow_mut().history.take_saved()
    }

    pub fn checkpoint(&self, samples: impl IntoIterator<Item = Viewed>) {
        let samples: Vec<_> = samples
            .into_iter()
            .filter_map(|viewed| {
                let at = viewed.activity?;
                let mut state = self.0.state.borrow_mut();
                if let Some(later) = state.waiting_for_mode(&viewed) {
                    later.push(AfterMode::Checkpoint(viewed.key, viewed.saved, at));
                    None
                } else {
                    Some((viewed.key, viewed.saved, at))
                }
            })
            .collect();
        self.0.state.borrow_mut().history.checkpoint_batch(samples);
    }

    /// Never waits for the disk or for another process. Memory has the new
    /// place as soon as its key is known. A save that fails later is among the
    /// failures. Returns false if it could not even start.
    pub fn save(&self, viewed: Viewed) -> bool {
        let mut state = self.0.state.borrow_mut();
        if let Some(later) = state.waiting_for_mode(&viewed) {
            later.push(AfterMode::Save(viewed));
            true
        } else {
            state.save(viewed)
        }
    }

    /// Only what is on its way to the disk already.
    fn settle_writes(&self, until: Option<Instant>) -> bool {
        let state = &mut *self.0.state.borrow_mut();
        let mut history_done = state.history.settle(until);
        state.edits.settle(until);
        if std::mem::take(&mut state.edits.owed_changed) {
            state.history.owe(&state.edits.owed);
            history_done = state.history.settle(until);
        }
        history_done && state.edits.pending.is_empty()
    }

    pub fn finish_before_exit(&self) {
        self.finish_by(exit_deadline());
    }

    fn finish_by(&self, until: Option<Instant>) {
        self.0.state.borrow_mut().edits.retry_owed();
        if !self.settle(until) {
            eprintln!("Timed out saving playback progress before exit");
            let state = &mut *self.0.state.borrow_mut();
            state.history.abandon_writes();
            for pending in &mut state.edits.pending {
                pending.edit.abandon();
            }
        }
    }

    /// The record of a video that is about to start and where to resume it.
    /// Browsing falls back to the place reached in the series.
    pub fn resume(
        &self,
        key: &str,
        series: Option<&Series>,
        browsing: bool,
        navigating: bool,
    ) -> Option<(PlaybackPosition, u64)> {
        let state = &mut *self.0.state.borrow_mut();
        // An individual place cannot have a series rewatch mark. Only the
        // fallback to the episode itself needs to read the preferences.
        if browsing && let Some(saved) = state.history.get(&History::browsing_key(key)) {
            return Some((saved.clone(), saved.resume_at()));
        }
        let saved = state.history.get(key)?;
        let position = match series.filter(|_| !browsing) {
            None => series::resume_at(key, saved),
            Some(series) => {
                let (position, edit) = series.prepare_replay(key, saved, navigating);
                state.edits.track(Edit::Watched, edit);
                position
            }
        };
        Some((saved.clone(), position))
    }

    /// The marks to show in the episode list. Older ones that only follow from
    /// the history are stored on the way.
    pub fn remember_watched(&self, series: &Series) -> Vec<bool> {
        let state = &mut *self.0.state.borrow_mut();
        let (statuses, edit) = match series.remember_watched_statuses(&state.history) {
            Ok((statuses, edit)) => (statuses, Ok(edit)),
            Err(error) => (series.watched_statuses(&state.history), Err(error)),
        };
        state.edits.track(Edit::Watched, edit);
        statuses
    }

    /// Returns false if the mark could not be changed.
    pub fn set_watched(&self, series: &Series, index: usize, watched: bool, title: &str) -> bool {
        let edit = series.set_watched(index, watched);
        let what = Edit::Episode(title.to_owned());
        self.0.state.borrow_mut().edits.track(what, edit.map(Some))
    }

    /// `open` holds the episodes in this range that are still playing. `done`
    /// gets None if the marks could not be changed.
    ///
    /// Clearing them is refused if the place in one of these cannot be saved.
    /// The marks change once the places are on disk, and `done` waits until the
    /// marks are as well.
    pub fn mark_through(
        &self,
        series: &Arc<Series>,
        last: usize,
        watched: bool,
        open: Vec<Viewed>,
        done: impl FnOnce(Option<WatchedChange>) + 'static,
    ) {
        let target = Target::Range(series.key().to_owned());
        let (episodes, asked) = (Arc::clone(series), series::mark_revision());
        let run = move |task: Task| async move {
            let marked = if watched {
                task.tick_through(&episodes, last, asked).await
            } else {
                task.clear_through(&episodes, last, asked, open).await
            };
            marked
                .map_err(|error| task.with(|state| state.fail(Edit::Range, error)))
                .ok()
        };
        let until = crate::state_file::stall_deadline();
        let mut operation = self.operation(target, until, run, done);
        if !watched {
            operation.clearing(series, last);
        }
        self.enqueue(operation);
    }

    pub fn undo(&self, change: &WatchedChange) {
        let change = change.clone();
        self.edit_settings(Target::Settings, Edit::Range, move |_| change.undo(), || ());
    }

    pub fn set_ending_seconds(
        &self,
        series: &Arc<Series>,
        original: Option<u32>,
        seconds: Option<u32>,
    ) {
        let target = Target::Ending(series.key().to_owned(), seconds);
        let series = Arc::clone(series);
        let edit = move |state: &mut State| {
            state.edits.catch_up();
            series.set_ending_seconds(original, seconds, &state.history, state.edits.unconfirmed())
        };
        self.edit_settings(target, Edit::Ending, edit, || ());
    }

    /// For an edit that counts as soon as no other process has the settings.
    fn edit_settings(
        &self,
        target: Target,
        what: Edit,
        edit: impl FnMut(&mut State) -> io::Result<PreferenceEdit> + 'static,
        done: impl FnOnce() + 'static,
    ) {
        let run = move |task: Task| async move {
            let edit = task.edit(|_| Ok(true), edit).await;
            task.with(|state| state.edits.track(what, edit.map(Some)));
        };
        self.start(target, run, move |()| done());
    }

    /// Fills the gaps of this series with what `former` knows. `done` gets the
    /// added marks and the positions accepted under the history lock, which may
    /// still be on their way to the disk, or None if that failed.
    ///
    /// Marks go first. A missing position brings the question back, while one
    /// without its marks would look like a new viewing here. If the positions
    /// cannot follow, the marks go back. If they get lost later, the next copy
    /// completes this one.
    pub fn copy_former(
        &self,
        series: &Arc<Series>,
        former: &Former,
        done: impl FnOnce(Option<Added>) + 'static,
    ) {
        let target = Target::Former(series.key().to_owned());
        let (series, former) = (Arc::clone(series), former.clone());
        let run = move |task: Task| async move { task.copy(&series, &former).await };
        self.start(target, run, done);
    }

    /// Takes a copy out again, and never offers it again.
    pub fn undo_former(&self, series: &Series, added: &Added, done: impl FnOnce() + 'static) {
        let target = Target::Former(series.key().to_owned());
        let (keys, added) = (series.keys().to_vec(), added.clone());
        let run = move |task: Task| async move { task.take_out(&keys, &added).await };
        self.start(target, run, move |()| done());
    }

    /// Never offers the progress of another folder to this series again.
    pub fn decline_former(
        &self,
        series: &Arc<Series>,
        former: &Former,
        done: impl FnOnce() + 'static,
    ) {
        let target = Target::Former(series.key().to_owned());
        let (series, former) = (Arc::clone(series), former.clone());
        let decline = move |_: &mut State| series.decline(&former);
        self.edit_settings(target, Edit::DeclineFormer, decline, done);
    }

    /// `done` waits for the disk, since several windows change with the mode.
    /// It gets the error to show.
    pub fn turn_on_series(
        &self,
        series: &Arc<Series>,
        done: impl FnOnce(io::Result<()>) + 'static,
    ) {
        let target = Target::Mode(series.key().to_owned());
        let series = Arc::clone(series);
        let run =
            move |task: Task| async move { task.change_mode(|| series.remember_folder()).await };
        self.start(target, run, done);
    }

    /// `open` holds the videos of this folder. Their places have to be on disk
    /// first, because from then on they save under another key.
    pub fn turn_off_series(
        &self,
        series: &Arc<Series>,
        open: Vec<Viewed>,
        done: impl FnOnce(Result<(), TurnOffError>) + 'static,
    ) {
        let target = Target::Mode(series.key().to_owned());
        let series = Arc::clone(series);
        // Saves can come in even while this operation waits for its turn.
        self.0
            .state
            .borrow_mut()
            .turning_off
            .entry(series.key().to_owned())
            .or_default();
        let run = move |task: Task| async move {
            let result = if task.save_places(open).await {
                let changed = task.change_mode(|| series.disable_series_mode()).await;
                changed.map_err(TurnOffError::Preference)
            } else {
                Err(TurnOffError::Position)
            };
            // An open waiting for the mode can resume as soon as done runs.
            task.with(|state| state.after_mode(series.key(), result.is_ok()));
            result
        };
        self.start(target, run, done);
    }

    /// See `History::start_new`. `done` gets the same as `moved` there, and only
    /// once that is certain. If this takes too long and can no longer be called
    /// off, `slow` is called first.
    pub fn start_new_history(
        &self,
        slow: impl FnOnce() + 'static,
        done: impl FnOnce(io::Result<Option<PathBuf>>) + 'static,
    ) {
        let shared = Rc::downgrade(&self.0);
        let run = move |task: Task| async move { task.start_new_history().await };
        self.start(Target::History, run, move |started| match started {
            Started::Known(result) => done(result),
            Started::Late(write, moved) => {
                let Some(progress) = shared.upgrade().map(Progress) else {
                    return;
                };
                let rest = move |task: Task| async move {
                    let result = task.new_history(&write, &moved).await;
                    result.expect("there is no limit")
                };
                progress.go_on(Target::History, rest, done);
                slow();
            }
        });
    }
}

impl State {
    /// A window can close before it hears that the mode changed.
    fn waiting_for_mode(&mut self, viewed: &Viewed) -> Option<&mut Vec<AfterMode>> {
        self.turning_off.get_mut(viewed.folder.as_ref()?)
    }

    /// Keep playback order and timestamps. A failed switch still has to count
    /// every completion, including one followed by a rewind.
    fn after_mode(&mut self, folder: &str, off: bool) {
        let later = self.turning_off.remove(folder).unwrap_or_default();
        for place in later {
            match place {
                AfterMode::Save(mut viewed) => {
                    if off {
                        viewed.key = History::browsing_key(&viewed.key);
                        viewed.series = None;
                        viewed.viewing = None;
                    }
                    self.save(viewed);
                }
                AfterMode::Checkpoint(mut key, saved, at) => {
                    if off {
                        key = History::browsing_key(&key);
                    }
                    self.history.checkpoint_batch([(key, saved, at)]);
                }
            }
        }
    }

    fn save(&mut self, viewed: Viewed) -> bool {
        let Viewed {
            key,
            saved,
            activity,
            series,
            viewing,
            ..
        } = viewed;
        let position = saved.position_ns;
        let edits = &mut self.edits;
        edits.retry_owed();
        let started =
            self.history
                .save_progress(key.clone(), saved.clone(), activity, |replaced| {
                    let series = series.as_ref();
                    let completion =
                        series.and_then(|s| s.completion(&key, replaced, &saved, viewing));
                    if let Some(completion) = completion {
                        edits.complete(completion);
                    }
                });
        let write = match started {
            Ok(Some(write)) => write,
            Ok(None) => return true,
            Err(error) => {
                self.edits.failures.push(Failure::History(error));
                return false;
            }
        };
        // A position near the end counts as watched, even without a mark.
        (self.edits.marks_changed)();
        if series.is_some() {
            let edit = series::settle_rewatch(&key, position, viewing, write);
            self.edits.track(Edit::Watched, edit.map(Some));
        }
        true
    }

    /// Recovery can have some from the last session.
    fn take_over_owed(&mut self) {
        let edits = &mut self.edits;
        for completion in self.history.owed() {
            if !edits.owed.contains(completion) {
                edits.owed.push(completion.clone());
            }
        }
        edits.owed_changed = !edits.owed.is_empty();
        edits.retry_owed();
    }

    /// A rewatch passes over the position in history, so that has to be up to
    /// date with episodes that are still open. Without it they would resume at
    /// the place that they save later.
    ///
    /// Returns the writes that have to succeed. The caller reports the error if
    /// one does not. One message is enough.
    fn save_open(&mut self, mut open: Vec<Viewed>) -> io::Result<Quiet> {
        newest_first(&mut open, |viewed| viewed.activity);
        let known = self.edits.failures.len();
        let mut saves = Vec::new();
        for viewed in open {
            let key = viewed.key.clone();
            if !self.save(viewed) {
                for failure in self.edits.failures.drain(known..) {
                    eprintln!("Could not save an open episode: {failure:?}");
                }
                return Err(unsaved_place());
            }
            // An earlier save can have been about the same place.
            saves.extend(self.history.latest_save(&key));
        }
        Ok(Quiet::new(saves))
    }

    /// A window can have saved its first look at one of these while the copy was
    /// on its way. The first look gives way, as it would have before the copy.
    fn keep_copied(&mut self, positions: &CopyWrite) {
        for copy in positions.copies() {
            let here = self.history.get(&copy.to);
            if here.is_none_or(|here| !here.gives_way_to(copy.saved.position_ns)) {
                continue;
            }
            let (key, saved) = (copy.to.clone(), copy.saved.clone());
            let now = Some(Instant::now());
            match self.history.save_progress(key, saved, now, |_| ()) {
                Ok(Some(write)) => {
                    let position = copy.saved.position_ns;
                    let edit = series::settle_rewatch(&copy.to, position, None, write);
                    self.edits.track(Edit::Watched, edit.map(Some));
                }
                Ok(None) => {}
                Err(error) => self.edits.failures.push(Failure::History(error)),
            }
        }
    }

    /// The saves that failed after readers had already seen their result.
    fn take_undone_saves(&mut self) -> Vec<io::Error> {
        let errors: Vec<_> = std::iter::from_fn(|| self.history.take_save_error()).collect();
        if !errors.is_empty() {
            (self.edits.marks_changed)();
        }
        errors
    }
}

fn unsaved_place() -> io::Error {
    io::Error::other("your place could not be saved")
}

impl Task {
    async fn change_mode(
        &self,
        mut change: impl FnMut() -> io::Result<PreferenceEdit>,
    ) -> io::Result<()> {
        let edit = self.edit(|_| Ok(true), |_| change()).await?;
        // Nothing else changes these settings while an operation is running.
        let way_back = edit.way_back();
        self.confirm(Edit::SeriesMode, edit, |_| way_back()).await
    }

    /// Whether these places and all earlier ones are on disk in time. Reports
    /// every failure on the way.
    async fn save_places(&self, mut open: Vec<Viewed>) -> bool {
        newest_first(&mut open, |viewed| viewed.activity);
        let saves = self.with(|state| {
            let started = open.into_iter().all(|viewed| state.save(viewed));
            started.then(|| state.history.outstanding())
        });
        let Some(saves) = saves else { return false };
        let done = |state: &mut State| {
            let waits = saves.iter().any(|save| state.history.awaits(save));
            (!waits).then(|| saves.iter().all(Receipt::succeeded))
        };
        self.wait(done).await.unwrap_or(false)
    }

    async fn copy(&self, series: &Series, former: &Former) -> Option<Added> {
        let report = |failure| self.with(|state| state.edits.failures.push(failure));
        let failed = |error| report(Failure::Preference(Edit::Former, error));
        let keys: Vec<_> = [series.keys(), former.keys()].concat();
        let earlier = self.with(|state| state.history.outstanding());
        let settled = |state: &State| {
            let history = &state.history;
            !earlier.iter().any(|save| history.awaits(save)) && !history.saves_any(&keys)
        };
        if self
            .wait(|state| settled(state).then_some(()))
            .await
            .is_none()
        {
            report(Failure::History(io::ErrorKind::TimedOut.into()));
            return None;
        }
        // What this folder lacks depends on the places in it.
        let mark = |state: &mut State| {
            state.edits.catch_up();
            series.copy_marks(former, &state.history, state.edits.unconfirmed())
        };
        let marked = self.edit(|state| Ok(settled(state)), mark).await;
        let (edit, marked) = marked.map_err(failed).ok()?;
        let take_back = |_: &mut State| marked.take_back();
        let marks = self.confirm(Edit::Former, edit, take_back).await;
        marks.map_err(failed).ok()?;

        let Ok(positions) = self.copy_positions(&marked, &keys).await else {
            self.with(|state| {
                let restored = marked.take_back();
                state.edits.track(Edit::Former, restored.map(Some));
            });
            return None;
        };
        let added = marked.added(positions);
        self.with(|state| {
            state.keep_copied(&added.positions);
            // The user need not hear about this one. The positions show that a
            // note which could not be removed is out of date.
            if let Ok(Some(edit)) = added.finish() {
                state.edits.push(None, edit, Vec::new());
            }
            (state.edits.marks_changed)();
        });
        Some(added)
    }

    /// An error has been reported.
    async fn copy_positions(&self, marked: &Marked, keys: &[String]) -> Result<CopyWrite, ()> {
        let report = |error| {
            self.with(|state| state.edits.failures.push(Failure::History(error)));
        };
        let start = |state: &mut State| {
            let settled = !state.history.saves_any(keys);
            settled.then(|| marked.start_positions(&mut state.history))
        };
        let started = self.wait(start).await;
        let started = started.unwrap_or_else(|| Err(io::ErrorKind::TimedOut.into()));
        let Some(write) = started.map_err(report)? else {
            return Ok(CopyWrite::default());
        };
        self.shown(&write).await?;
        Ok(CopyWrite::of(write))
    }

    async fn take_out(&self, keys: &[String], added: &Added) {
        let report = |failure| self.with(|state| state.edits.failures.push(failure));
        let earlier = self.with(|state| state.history.outstanding());
        let settled = |state: &State| {
            let history = &state.history;
            !earlier.iter().any(|save| history.awaits(save)) && !history.saves_any(keys)
        };
        if self
            .wait(|state| settled(state).then_some(()))
            .await
            .is_none()
        {
            return report(Failure::History(io::ErrorKind::TimedOut.into()));
        }
        let undo = |state: &mut State| {
            let edit = added.undo()?;
            state.edits.track(Edit::Former, Ok(Some(edit)));
            Ok(added.positions.start_undo(&mut state.history))
        };
        match self.edit(|state| Ok(settled(state)), undo).await {
            Ok(Ok(Some(write))) => {
                let _ = self.shown(&write).await;
            }
            Ok(Ok(None)) => {}
            Ok(Err(error)) => report(Failure::History(error)),
            Err(error) => report(Failure::Preference(Edit::Former, error)),
        }
        self.with(|state| (state.edits.marks_changed)());
    }

    /// Pauses until readers see this merge. If that takes too long, it never
    /// happens. An error has been or will be reported.
    async fn shown(&self, write: &Receipt) -> Result<(), ()> {
        let result = |state: &State| {
            let settled = write.shown() || !state.history.awaits(write);
            settled.then(|| write.shown().then_some(()).ok_or(()))
        };
        if let Some(result) = self.wait(|state| result(state)).await {
            return result;
        }
        self.with(|state| {
            if write.withdraw() {
                let error = io::ErrorKind::TimedOut.into();
                state.edits.failures.push(Failure::History(error));
                return Err(());
            }
            // The writer was faster.
            state.history.settle(Some(Instant::now()));
            result(state).unwrap_or(Err(()))
        })
    }

    async fn start_new_history(&self) -> Started {
        let moved = Moved::default();
        let write = match self.with(|state| state.history.start_new(&moved)) {
            Ok(write) => write,
            Err(error) => return Started::Known(Err(error)),
        };
        match self.new_history(&write, &moved).await {
            Some(result) => Started::Known(result),
            None if write.withdraw() => Started::Known(Err(io::ErrorKind::TimedOut.into())),
            None => Started::Late(write, moved),
        }
    }

    /// What has become of it. None if that is not known by the limit.
    async fn new_history(
        &self,
        write: &Receipt,
        moved: &Moved,
    ) -> Option<io::Result<Option<PathBuf>>> {
        let finished = |state: &mut State| (!state.history.awaits(write)).then_some(());
        self.wait(finished).await?;
        self.with(|state| {
            state.take_over_owed();
            (state.edits.marks_changed)();
        });
        let moved = moved.lock().unwrap_or_else(PoisonError::into_inner).take();
        Some(moved.unwrap_or_else(|| Err(io::Error::other("the state writer stopped"))))
    }

    async fn tick_through(
        &self,
        series: &Series,
        last: usize,
        asked: u64,
    ) -> io::Result<WatchedChange> {
        let mark = |state: &mut State| {
            state.edits.catch_up();
            let marked = series.set_watched_through_since(last, true, &state.history, asked);
            let (change, edit) = marked?;
            state.edits.track(Edit::Range, Ok(Some(edit)));
            Ok(change)
        };
        self.edit(|_| Ok(true), mark).await
    }

    async fn clear_through(
        &self,
        series: &Series,
        last: usize,
        asked: u64,
        open: Vec<Viewed>,
    ) -> io::Result<WatchedChange> {
        // An earlier save that fails may be about a video that has nothing to
        // do with these.
        let earlier = self.with(|state| state.history.outstanding());
        let places = self.with(|state| state.save_open(open))?;
        let keys = &series.keys()[..=last];
        // An episode starts over only if its old place is known for good.
        // Saves of other videos that begin later do not matter, so they cannot
        // hold this up.
        let ready = |state: &mut State| {
            let history = &state.history;
            if places.0.iter().any(|s| s.failed() && !history.awaits(s)) {
                (state.edits.marks_changed)();
                return Err(unsaved_place());
            }
            let waits = earlier.iter().chain(&places.0).any(|s| history.awaits(s));
            Ok(!waits && !history.saves_any(keys))
        };
        let clear = |state: &mut State| {
            state.edits.catch_up();
            series.set_watched_through_since(last, false, &state.history, asked)
        };
        let (change, edit) = self.edit(ready, clear).await?;
        // The open episodes start a new viewing once this has succeeded.
        let take_back = |_: &mut State| change.take_back();
        self.confirm(Edit::Range, edit, take_back).await?;
        Ok(change)
    }
}

impl Edits {
    /// Returns false if the edit could not be made. One whose write fails later
    /// is undone and reported by `settle`.
    fn track(&mut self, what: Edit, edit: io::Result<Option<PreferenceEdit>>) -> bool {
        match edit {
            Ok(edit) => {
                if let Some(edit) = edit {
                    self.push(Some(what), edit, Vec::new());
                    (self.marks_changed)();
                }
                true
            }
            Err(error) => {
                self.failures.push(Failure::Preference(what, error));
                false
            }
        }
    }

    fn push(&mut self, what: Option<Edit>, edit: PreferenceEdit, completions: Vec<Completion>) {
        // A viewing while a range was ticked can fail along with that tick.
        // Undo must still restore the old mark, even when the viewing retries.
        let undone = if what == Some(Edit::Range) {
            self.unconfirmed()
                .filter(|c| edit.removed_tick(&c.key))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        self.pending.push(Pending {
            what,
            edit,
            completions,
            undone,
            awaited: None,
        });
    }

    fn push_awaited(&mut self, what: Edit, edit: PreferenceEdit, answer: &Answer) {
        self.pending.push(Pending {
            what: Some(what),
            edit,
            completions: Vec::new(),
            undone: Vec::new(),
            awaited: Some(answer.clone()),
        });
        (self.marks_changed)();
    }

    /// The user is about to hear that this edit failed. From now on its real
    /// result is nobody's concern.
    fn forget(&mut self, answer: &Answer) {
        for pending in &mut self.pending {
            let theirs = pending.awaited.as_ref();
            if theirs.is_some_and(|theirs| Rc::ptr_eq(&theirs.0, &answer.0)) {
                pending.what = None;
                pending.awaited = None;
            }
        }
    }

    fn complete(&mut self, completion: Completion) {
        match series::save_completions(vec![completion.clone()]) {
            Ok(edit) => {
                self.push(Some(Edit::Watched), edit, vec![completion]);
                (self.marks_changed)();
            }
            Err(error) => {
                self.failures
                    .push(Failure::Preference(Edit::Watched, error));
                self.owe(completion);
            }
        }
    }

    fn owe(&mut self, completion: Completion) {
        if !self.owed.contains(&completion) {
            self.owed.push(completion);
            self.owed_changed = true;
        }
    }

    /// All of them in one edit, so that a file which stays locked holds up the
    /// saves behind it only once.
    fn retry_owed(&mut self) {
        let retries = |pending: &Pending| {
            let saves = &pending.completions;
            saves
                .iter()
                .chain(&pending.undone)
                .any(|completion| self.owed.contains(completion))
        };
        if self.owed.is_empty() || self.pending.iter().any(retries) {
            return;
        }
        // The user has heard of these. What cannot start now is tried again.
        if let Ok(edit) = series::save_completions(self.owed.clone()) {
            self.push(None, edit, self.owed.clone());
            (self.marks_changed)();
        }
    }

    /// Includes attempts that can still fail while a later edit is queued.
    fn unconfirmed(&self) -> impl Iterator<Item = &Completion> {
        let pending = self.pending.iter().flat_map(|p| &p.completions);
        self.owed
            .iter()
            .chain(pending)
            .filter(|c| !self.pending.iter().any(|p| p.undone.contains(c)))
    }

    /// For an edit that starts from the present marks or changes the rule for
    /// them. An episode whose mark could not be saved looks unwatched. The edit
    /// would pass it over, and the mark could come back later or be lost.
    fn catch_up(&mut self) {
        self.settle(Some(Instant::now()));
        self.retry_owed();
    }

    fn settle(&mut self, until: Option<Instant>) {
        for mut pending in std::mem::take(&mut self.pending) {
            let Some(result) = pending.edit.result(until) else {
                self.pending.push(pending);
                continue;
            };
            let saved = result.is_ok();
            if let Some(answer) = pending.awaited {
                if !saved {
                    (self.marks_changed)();
                }
                answer.0.replace(Some(result));
            } else if let Err(error) = result {
                if let Some(what) = pending.what {
                    self.failures.push(Failure::Preference(what, error));
                }
                (self.marks_changed)();
            }
            if saved {
                pending.completions.extend(pending.undone);
            }
            for completion in pending.completions {
                if !saved {
                    self.owe(completion);
                } else if self.owed.contains(&completion) {
                    self.owed.retain(|owed| *owed != completion);
                    self.owed_changed = true;
                }
            }
        }
    }
}
