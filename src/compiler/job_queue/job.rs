//! See [`Job`] and [`Work`].

use std::fmt;
use std::mem;

use std::sync::Arc;

use super::JobState;
use crate::compiler::fingerprint::{DirtyReason, Fingerprint};
use crate::util::CargoResult;

/// Represents a unit of [`Work`] with a [`Freshness`] for caller
/// to determine whether to re-execute or not.
pub struct Job {
    work: Work,
    /// Work to run *after* this job's completion has been signalled to the
    /// job queue (after `Message::Finish` for `Artifact::All`), so that
    /// dependents are unblocked immediately. Used for best-effort
    /// bookkeeping that must not delay dependents, such as shared-storage
    /// deduplication. Errors from post-finish work are logged, not fatal.
    post_finish: Option<Work>,
    /// Early-cutoff gate state: `(dep fingerprint, recorded API hash)` per
    /// dependency. When present, the job's work first checks at runtime
    /// whether every dep's `.rmeta` API hash is unchanged; if so it takes
    /// the fresh (replay) path, otherwise it compiles. See
    /// `fingerprint::prepare_target`.
    early_cutoff: Option<Vec<(Arc<Fingerprint>, u64)>>,
    /// Whether this job's main work restores outputs from the shared CAS
    /// instead of running rustc (used for the `Restoring` status verb).
    restored_from_cas: bool,
    fresh: Freshness,
}

/// The basic unit of work.
///
/// Each proc should send its description before starting.
/// It should send either once or close immediately.
pub struct Work {
    inner: Box<dyn FnOnce(&JobState<'_, '_>) -> CargoResult<()> + Send>,
}

impl Work {
    /// Creates a unit of work.
    pub fn new<F>(f: F) -> Work
    where
        F: FnOnce(&JobState<'_, '_>) -> CargoResult<()> + Send + 'static,
    {
        Work { inner: Box::new(f) }
    }

    /// Creates a unit of work that does nothing.
    pub fn noop() -> Work {
        Work::new(|_| Ok(()))
    }

    /// Consumes this work by running it.
    pub fn call(self, tx: &JobState<'_, '_>) -> CargoResult<()> {
        (self.inner)(tx)
    }

    /// Creates a new unit of work that chains `next` after ourself.
    pub fn then(self, next: Work) -> Work {
        Work::new(move |state| {
            self.call(state)?;
            next.call(state)
        })
    }
}

impl Job {
    /// Creates a new job that does nothing.
    pub fn new_fresh() -> Job {
        Job {
            work: Work::noop(),
            post_finish: None,
            early_cutoff: None,
            restored_from_cas: false,
            fresh: Freshness::Fresh,
        }
    }

    /// Creates a new job representing a unit of work.
    pub fn new_dirty(work: Work, dirty_reason: DirtyReason) -> Job {
        Job {
            work,
            post_finish: None,
            early_cutoff: None,
            restored_from_cas: false,
            fresh: Freshness::Dirty(dirty_reason),
        }
    }

    /// Consumes this job by running its main work, returning the result of
    /// the computation along with any post-finish work that has not run yet.
    pub fn run_main(self, state: &JobState<'_, '_>) -> (CargoResult<()>, Option<Work>) {
        let Job {
            work, post_finish, ..
        } = self;
        (work.call(state), post_finish)
    }

    /// Whether this job has work to run after its completion is signalled.
    pub fn has_post_finish(&self) -> bool {
        self.post_finish.is_some()
    }

    /// Attaches early-cutoff gate state to this job.
    pub fn set_early_cutoff(&mut self, deps: Vec<(Arc<Fingerprint>, u64)>) {
        self.early_cutoff = Some(deps);
    }

    /// Whether this job carries early-cutoff gate state.
    pub fn has_early_cutoff(&self) -> bool {
        self.early_cutoff.is_some()
    }

    /// The early-cutoff gate state, if any.
    pub fn early_cutoff_deps(&self) -> Option<&Vec<(Arc<Fingerprint>, u64)>> {
        self.early_cutoff.as_ref()
    }

    /// Marks this job as restoring its outputs from the shared CAS.
    pub fn set_restored_from_cas(&mut self) {
        self.restored_from_cas = true;
    }

    /// Whether this job restores its outputs from the shared CAS.
    pub fn restored_from_cas(&self) -> bool {
        self.restored_from_cas
    }

    /// Returns whether this job was fresh/dirty, where "fresh" means we're
    /// likely to perform just some small bookkeeping where "dirty" means we'll
    /// probably do something slow like invoke rustc.
    pub fn freshness(&self) -> &Freshness {
        &self.fresh
    }

    /// Chains the given work by putting it in front of our own unit of work.
    pub fn before(&mut self, next: Work) {
        let prev = mem::replace(&mut self.work, Work::noop());
        self.work = next.then(prev);
    }

    /// Chains the given work by putting it after of our own unit of work.
    pub fn after(&mut self, next: Work) {
        let prev = mem::replace(&mut self.work, Work::noop());
        self.work = prev.then(next);
    }

    /// Schedules the given work to run after this job's completion has been
    /// signalled to the job queue, so dependents are unblocked without
    /// waiting for it. Multiple post-finish works run in the order added.
    pub fn after_finish(&mut self, next: Work) {
        self.post_finish = Some(match self.post_finish.take() {
            Some(prev) => prev.then(next),
            None => next,
        });
    }
}

impl fmt::Debug for Job {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Job {{ ... }}")
    }
}

/// Indication of the freshness of a package.
///
/// A fresh package does not necessarily need to be rebuilt (unless a dependency
/// was also rebuilt), and a dirty package must always be rebuilt.
#[derive(Debug, Clone)]
pub enum Freshness {
    Fresh,
    Dirty(DirtyReason),
}

impl Freshness {
    pub fn is_dirty(&self) -> bool {
        matches!(self, Freshness::Dirty(_))
    }

    pub fn is_fresh(&self) -> bool {
        matches!(self, Freshness::Fresh)
    }
}
