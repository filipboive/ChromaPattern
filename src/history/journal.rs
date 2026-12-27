//! Handoff between the folder writer and the thread showing the history.
//!
//! During a run of saves there are two confirmed views. The writer starts
//! each merge with the activity of its last success. GTK uses the last success
//! it has collected, with the remaining saves applied, even if the writer has
//! already moved on. Only the latest merge crosses with a batch of results.
//!
//! Playback needs the positions of a copy as soon as they are settled, before
//! they are on disk. So the writer offers what it has merged under the lock and
//! goes on to write it. It never waits for GTK in between. Until the writer has
//! come that far, GTK can still withdraw the copy.
use super::{
    Activity, Copied, Item, LoadStatus, OrderedHistory, Records, Recovery, Save, edit_history,
};
use crate::state_file::{announce, queue_write};
use std::{
    collections::VecDeque,
    io,
    path::Path,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    time::Instant,
};

pub(super) enum Write {
    Playback {
        save: Arc<Save>,
        predicted: Option<u64>,
    },
    Merge(Plan),
    /// Reads the file anew, after a repair.
    Fresh(FreshPlan),
}

/// Asks its argument before it changes anything.
pub(super) type FreshPlan =
    Box<dyn FnOnce(&dyn Fn() -> bool) -> io::Result<(Vec<Item>, Fresh)> + Send>;

/// What else comes with a history that was read anew.
#[derive(Debug)]
pub(super) struct Fresh {
    pub load_status: LoadStatus,
    /// If the session had none. A damaged history can be the reason.
    pub recovery: Option<io::Result<(Recovery, Option<io::Error>)>>,
}

/// Runs under the lock. Returns the records that it dropped, what recovery has
/// to know about the others, and what an undo has to know.
pub(super) type Plan =
    Box<dyn FnOnce(&mut OrderedHistory) -> (Vec<Item>, (Change, Vec<Copied>)) + Send>;

impl Write {
    fn commit(
        self,
        path: &Path,
        mut activity: Activity,
        receipt: &Receipt,
        inbox: &Inbox,
    ) -> io::Result<Merge> {
        let (edit, change, previous) = match self {
            Self::Playback { save, .. } => {
                let (edit, previous) = edit_history(path, |history| {
                    let (replaced, evicted) = save.insert_into(history, &mut activity);
                    (evicted, replaced)
                })?;
                // The insertion replaced all other entries with this key.
                // The new position survives unless this same save evicted it.
                let retained = !edit.evicted.iter().any(|(key, _)| *key == save.key);
                (edit, Change::Playback { save, retained }, previous)
            }
            Self::Merge(plan) => {
                let (edit, (change, copies)) = edit_history(path, plan)?;
                super::forget_missing(&mut activity, &edit.items);
                let records = Records {
                    items: edit.items.clone(),
                    activity: activity.clone(),
                };
                if !inbox.offer(receipt, copies, records) {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                (edit, change, None)
            }
            Self::Fresh(plan) => {
                let (items, fresh) = plan(&|| receipt.accept(Vec::new()))?;
                // An operation can still save an older place of these.
                super::forget_missing(&mut activity, &items);
                return Ok(Merge {
                    records: Records { items, activity },
                    effect: Effect {
                        change: Change::Fresh(Some(fresh)),
                        evicted: Vec::new(),
                    },
                    previous: None,
                });
            }
        };
        edit.pending.write(path)?;
        let records = Records {
            items: edit.items,
            activity,
        };
        let effect = Effect {
            change,
            evicted: edit.evicted,
        };
        Ok(Merge {
            records,
            effect,
            previous,
        })
    }
}

/// The positions this write can vouch for when updating checkpoints. Another
/// key seen during the merge might belong to a different process.
#[derive(Debug)]
pub(super) struct Effect {
    pub change: Change,
    pub evicted: Vec<Item>,
}

#[derive(Debug)]
pub(super) enum Change {
    Playback {
        save: Arc<Save>,
        /// A late close can be evicted by the very same save.
        retained: bool,
    },
    Copy {
        start: Instant,
        positions: Vec<Item>,
    },
    Undo {
        /// Originals that are back in the place of their copies.
        restored: Vec<Item>,
    },
    /// The history takes this out.
    Fresh(Option<Fresh>),
}

impl Change {
    /// Nothing was there to copy.
    pub fn is_empty_copy(&self) -> bool {
        matches!(self, Self::Copy { positions, .. } if positions.is_empty())
    }
}

struct Merge {
    records: Records,
    effect: Effect,
    previous: Option<u64>,
}

/// A result per submission, but just one full history however long GTK has
/// been away. A failed write advances only the list of results.
#[derive(Debug, Default)]
struct Batch {
    latest: Arc<Records>,
    results: Vec<io::Result<Effect>>,
    /// The contents that the running write is about to save, for a merge.
    offered: Option<Records>,
}

#[derive(Debug)]
struct Inbox {
    batch: Mutex<Batch>,
    ready: Condvar,
}

impl Inbox {
    fn lock(&self) -> MutexGuard<'_, Batch> {
        self.batch.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns false if GTK has given up on this merge. Otherwise GTK finds the
    /// records with its next look.
    fn offer(&self, receipt: &Receipt, copies: Vec<Copied>, records: Records) -> bool {
        let mut batch = self.lock();
        if !receipt.accept(copies) {
            return false;
        }
        batch.offered = Some(records);
        drop(batch);
        announce();
        true
    }

    fn publish(&self, receipt: Receipt, result: io::Result<Merge>) {
        let (next, effect) = match result {
            Ok(merge) => {
                let mut status = receipt.lock();
                status.outcome = Outcome::Saved;
                status.previous_ns = merge.previous;
                drop(status);
                (Some(Arc::new(merge.records)), Ok(merge.effect))
            }
            Err(error) => {
                // A preference reader might already be projecting this
                // save. Leave its last prediction intact for that read.
                receipt.lock().outcome = Outcome::Failed;
                (None, Err(error))
            }
        };
        let mut batch = self.lock();
        let old = next.map(|next| std::mem::replace(&mut batch.latest, next));
        batch.results.push(effect);
        // GTK has it, or finds the result instead.
        let offered = batch.offered.take();
        drop(batch);
        self.ready.notify_one();
        // Free the previous history outside the lock.
        drop((old, offered));
    }

    /// Wait for all the requested writes or take the finished prefix at the
    /// deadline. Taking both under the same lock pairs each prefix with the
    /// exact file it produced. No waiting holds up the writer.
    fn collect(&self, count: usize, until: Option<Instant>) -> Batch {
        let mut batch = self.lock();
        while batch.results.len() < count {
            batch = match until {
                Some(until) => {
                    let Some(left) = until.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    self.ready
                        .wait_timeout(batch, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
                None => self
                    .ready
                    .wait(batch)
                    .unwrap_or_else(PoisonError::into_inner),
            };
        }
        if batch.results.len() == count {
            // No later merge needs this view. Move it to GTK even if the
            // worker still has a reference to this inbox.
            return std::mem::take(&mut *batch);
        }
        Batch {
            latest: Arc::clone(&batch.latest),
            results: std::mem::take(&mut batch.results),
            offered: batch.offered.take(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Pending,
    Saved,
    Failed,
}

#[derive(Debug)]
struct Status {
    outcome: Outcome,
    previous_ns: Option<u64>,
    /// Whoever waits for this save reports its failure.
    quiet: bool,
    /// For a merge, once it is certain what it does. It can still fail.
    copies: Option<Vec<Copied>>,
    /// GTK no longer wants this merge.
    withdrawn: bool,
    /// When readers first saw a merge.
    shown: Option<Instant>,
}

/// A decision following a save needs the position that particular write
/// replaces. A missing position under the lock is also a definitive answer.
#[derive(Clone, Debug)]
pub(crate) struct Receipt(Arc<Mutex<Status>>);

impl Receipt {
    fn lock(&self) -> MutexGuard<'_, Status> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn rebase(&self, previous: Option<u64>) {
        let mut status = self.lock();
        // The writer may already have advanced past the collected batch.
        if status.outcome == Outcome::Pending {
            status.previous_ns = previous;
        }
    }

    fn show(&self) -> Instant {
        *self.lock().shown.get_or_insert_with(Instant::now)
    }

    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Leaves it to the caller to report a failure, or no longer.
    pub fn set_quiet(&self, quiet: bool) {
        self.lock().quiet = quiet;
    }

    /// The writer goes ahead with a merge. Returns false if it must not.
    fn accept(&self, copies: Vec<Copied>) -> bool {
        let mut status = self.lock();
        if !status.withdrawn {
            status.copies = Some(copies);
        }
        !status.withdrawn
    }

    /// Stops a merge that the writer has not settled yet. Returns false if it
    /// has. The next look then finds it.
    pub fn withdraw(&self) -> bool {
        let mut status = self.lock();
        if status.copies.is_none() {
            // The caller reports that it took too long.
            status.quiet = true;
            status.withdrawn = true;
        }
        status.withdrawn
    }

    /// Whether readers see this merge, or have seen it before it failed.
    pub fn shown(&self) -> bool {
        self.lock().shown.is_some()
    }

    pub fn copies(&self) -> Vec<Copied> {
        self.lock().copies.clone().unwrap_or_default()
    }

    /// A prediction until the save succeeds. Do not apply the decision if
    /// the save failed.
    pub fn previous_ns(&self) -> Option<u64> {
        self.lock().previous_ns
    }

    pub fn succeeded(&self) -> bool {
        self.lock().outcome == Outcome::Saved
    }

    pub fn pending(&self) -> bool {
        self.lock().outcome == Outcome::Pending
    }

    pub fn failed(&self) -> bool {
        self.lock().outcome == Outcome::Failed
    }
}

#[derive(Debug)]
struct Submission {
    /// An identical save before a new history is not in that history.
    fresh: bool,
    replay: Option<Arc<Save>>,
    receipt: Receipt,
}

/// A merge depends on what it finds in the file, so nobody can replay it. While
/// it is the first one that is left, `offered` has its outcome.
#[derive(Debug)]
struct Run {
    outstanding: VecDeque<Submission>,
    confirmed: Arc<Records>,
    offered: Option<Records>,
    inbox: Arc<Inbox>,
    wait_on_drop: bool,
}

impl Run {
    fn submit(&mut self, path: &Path, write: Write) -> io::Result<Receipt> {
        let fresh = matches!(&write, Write::Fresh(_));
        let (replay, predicted) = match &write {
            Write::Playback { save, predicted } => (Some(Arc::clone(save)), *predicted),
            Write::Merge(_) | Write::Fresh(_) => (None, None),
        };
        let receipt = Receipt(Arc::new(Mutex::new(Status {
            outcome: Outcome::Pending,
            previous_ns: predicted,
            quiet: false,
            copies: None,
            withdrawn: false,
            shown: None,
        })));
        let target = path.to_owned();
        let source = Arc::clone(&self.inbox);
        let receiver = Arc::clone(&self.inbox);
        let (answer, offer) = (receipt.clone(), receipt.clone());
        queue_write(
            path,
            move || {
                // The folder queue serializes this with the previous publish.
                // Never keep the inbox locked for a file lock or a write.
                let latest = Arc::clone(&source.lock().latest);
                write.commit(&target, latest.activity.clone(), &offer, &source)
            },
            move |result| receiver.publish(answer, result),
        )?;
        self.wait_on_drop = true;
        self.outstanding.push_back(Submission {
            fresh,
            replay,
            receipt: receipt.clone(),
        });
        Ok(receipt)
    }
}

#[derive(Debug, Default)]
pub(super) struct Journal {
    run: Option<Run>,
}

impl Journal {
    pub fn len(&self) -> usize {
        self.run.as_ref().map_or(0, |run| run.outstanding.len())
    }

    pub fn confirmed(&self) -> Option<&Records> {
        Some(&self.run.as_ref()?.confirmed)
    }

    pub fn latest_write(&self) -> Option<Receipt> {
        Some(self.run.as_ref()?.outstanding.back()?.receipt.clone())
    }

    pub fn receipts(&self) -> impl Iterator<Item = &Receipt> {
        let outstanding = self.run.iter().flat_map(|run| &run.outstanding);
        outstanding.map(|submission| &submission.receipt)
    }

    pub fn latest_save(&self, key: &str) -> Option<Receipt> {
        let mut newest = self.run.as_ref()?.outstanding.iter().rev();
        let saves_it = |submission: &&Submission| {
            let save = submission.replay.as_ref();
            save.is_some_and(|save| save.key == key)
        };
        Some(newest.find(saves_it)?.receipt.clone())
    }

    /// A merge can be about any key.
    pub fn saves_any(&self, keys: &[&String]) -> bool {
        let mut outstanding = self.run.iter().flat_map(|run| &run.outstanding);
        outstanding.any(|submission| {
            let save = submission.replay.as_ref();
            save.is_none_or(|save| keys.contains(&&save.key))
        })
    }

    pub fn repeated(&self, save: &Save) -> bool {
        self.run.as_ref().is_some_and(|run| {
            let newest = run
                .outstanding
                .iter()
                .rev()
                .take_while(|entry| !entry.fresh);
            let mut saves = newest.filter_map(|entry| entry.replay.as_deref());
            saves.find(|other| other.key == save.key) == Some(save)
        })
    }

    pub fn submit(
        &mut self,
        path: &Path,
        items: &[Item],
        activity: &Activity,
        write: Write,
    ) -> io::Result<Receipt> {
        if let Some(run) = &mut self.run {
            return run.submit(path, write);
        }
        // Save the baseline before dispatch. Even the first write can
        // finish before queue_write returns.
        let confirmed = Arc::new(Records {
            items: items.to_vec(),
            activity: activity.clone(),
        });
        let inbox = Arc::new(Inbox {
            batch: Mutex::new(Batch {
                latest: Arc::clone(&confirmed),
                results: Vec::new(),
                offered: None,
            }),
            ready: Condvar::new(),
        });
        let mut run = Run {
            outstanding: VecDeque::new(),
            confirmed,
            offered: None,
            inbox,
            wait_on_drop: true,
        };
        let receipt = run.submit(path, write)?;
        self.run = Some(run);
        Ok(receipt)
    }

    /// Retire each write once, then project the remaining suffix only once.
    pub fn collect(
        &mut self,
        until: Option<Instant>,
        mut report: impl FnMut(io::Result<Effect>),
    ) -> Option<Records> {
        let run = self.run.as_mut()?;
        let Batch {
            latest,
            results,
            offered,
        } = run.inbox.collect(run.outstanding.len(), until);
        if results.is_empty() && offered.is_none() {
            return None;
        }
        if !results.is_empty() {
            run.offered = None;
        }
        let finished = run.outstanding.drain(..results.len());
        for (submission, mut result) in finished.zip(results) {
            if let Ok(effect) = &mut result {
                let shown = submission.receipt.show();
                // Until then a window could only play on from an older place.
                if let Change::Copy { start, .. } = &mut effect.change {
                    *start = shown;
                }
            }
            match result {
                Err(error) if submission.receipt.lock().quiet => {
                    eprintln!("Could not save playback history: {error}");
                }
                result => report(result),
            }
        }
        if run.outstanding.is_empty() {
            self.run = None;
            return Some(Arc::unwrap_or_clone(latest));
        }
        run.confirmed = latest;
        if offered.is_some() {
            run.offered = offered;
            run.outstanding[0].receipt.show();
        }
        let mut records = run.offered.as_ref().unwrap_or(&run.confirmed).clone();
        for submission in &run.outstanding {
            if let Some(save) = &submission.replay {
                let previous = records.get(&save.key).map(|value| value.position_ns);
                submission.receipt.rebase(previous);
                save.project(&mut records.items, &mut records.activity);
            }
        }
        Some(records)
    }

    pub fn abandon(&mut self) {
        // An application hold can keep the process alive after its last
        // window closes. A new window can still collect these results.
        if let Some(run) = &mut self.run {
            run.wait_on_drop = false;
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        if self.wait_on_drop && !self.outstanding.is_empty() {
            self.inbox.collect(self.outstanding.len(), None);
        }
    }
}
