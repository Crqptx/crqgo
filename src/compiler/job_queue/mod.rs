//! Management of the interaction between the main `cargo` and all spawned jobs.
//!
//! ## Overview
//!
//! This module implements a job queue. A job here represents a unit of work,
//! which is roughly a rustc invocation, a build script run, or just a no-op.
//! The job queue primarily handles the following things:
//!
//! * Spawns concurrent jobs. Depending on its [`Freshness`], a job could be
//!     either executed on a spawned thread or ran on the same thread to avoid
//!     the threading overhead.
//! * Controls the number of concurrency. It allocates and manages [`jobserver`]
//!     tokens to each spawned off rustc and build scripts.
//! * Manages the communication between the main `cargo` process and its
//!     spawned jobs. Those [`Message`]s are sent over a [`Queue`] shared
//!     across threads.
//! * Schedules the execution order of each [`Job`]. Priorities are determined
//!     when calling [`JobQueue::enqueue`] to enqueue a job. The scheduling is
//!     relatively rudimentary and could likely be improved.
//!
//! A rough outline of building a queue and executing jobs is:
//!
//! 1. [`JobQueue::new`] to simply create one queue.
//! 2. [`JobQueue::enqueue`] to add new jobs onto the queue.
//! 3. Consumes the queue and executes all jobs via [`JobQueue::execute`].
//!
//! The primary loop happens insides [`JobQueue::execute`], which is effectively
//! [`DrainState::drain_the_queue`]. [`DrainState`] is, as its name tells,
//! the running state of the job queue getting drained.
//!
//! ## Jobserver
//!
//! As of Feb. 2023, Cargo and rustc have a relatively simple jobserver
//! relationship with each other. They share a single jobserver amongst what
//! is potentially hundreds of threads of work on many-cored systems.
//! The jobserver could come from either the environment (e.g., from a `make`
//! invocation), or from Cargo creating its own jobserver server if there is no
//! jobserver to inherit from.
//!
//! Cargo wants to complete the build as quickly as possible, fully saturating
//! all cores (as constrained by the `-j=N`) parameter. Cargo also must not spawn
//! more than N threads of work: the total amount of tokens we have floating
//! around must always be limited to N.
//!
//! It is not really possible to optimally choose which crate should build
//! first or last; nor is it possible to decide whether to give an additional
//! token to rustc first or rather spawn a new crate of work. The algorithm in
//! Cargo prioritizes spawning as many crates (i.e., rustc processes) as
//! possible. In short, the jobserver relationship among Cargo and rustc
//! processes is **1 `cargo` to N `rustc`**. Cargo knows nothing beyond rustc
//! processes in terms of parallelism[^parallel-rustc].
//!
//! We integrate with the [jobserver] crate, originating from GNU make
//! [POSIX jobserver], to make sure that build scripts which use make to
//! build C code can cooperate with us on the number of used tokens and
//! avoid overfilling the system we're on.
//!
//! ## Scheduling
//!
//! The current scheduling algorithm is not really polished. It is simply based
//! on a dependency graph [`DependencyQueue`]. We continue adding nodes onto
//! the graph until we finalize it. When the graph gets finalized, it finds the
//! sum of the cost of each dependencies of each node, including transitively.
//! The sum of dependency cost turns out to be the cost of each given node.
//!
//! At the time being, the cost is just passed as a fixed placeholder in
//! [`JobQueue::enqueue`]. In the future, we could explore more possibilities
//! around it. For instance, we start persisting timing information for each
//! build somewhere. For a subsequent build, we can look into the historical
//! data and perform a PGO-like optimization to prioritize jobs, making a build
//! fully pipelined.
//!
//! ## Message queue
//!
//! Each spawned thread running a process uses the message queue [`Queue`] to
//! send messages back to the main thread (the one running `cargo`).
//! The main thread coordinates everything, and handles printing output.
//!
//! It is important to be careful which messages use [`push`] vs [`push_bounded`].
//! `push` is for priority messages (like tokens, or "finished") where the
//! sender shouldn't block. We want to handle those so real work can proceed
//! ASAP.
//!
//! `push_bounded` is only for messages being printed to stdout/stderr. Being
//! bounded prevents a flood of messages causing a large amount of memory
//! being used.
//!
//! `push` also avoids blocking which helps avoid deadlocks. For example, when
//! the diagnostic server thread is dropped, it waits for the thread to exit.
//! But if the thread is blocked on a full queue, and there is a critical
//! error, the drop will deadlock. This should be fixed at some point in the
//! future. The jobserver thread has a similar problem, though it will time
//! out after 1 second.
//!
//! To access the message queue, each running `Job` is given its own [`JobState`],
//! containing everything it needs to communicate with the main thread.
//!
//! See [`Message`] for all available message kinds.
//!
//! [^parallel-rustc]: In fact, `jobserver` that Cargo uses also manages the
//!     allocation of tokens to rustc beyond the implicit token each rustc owns
//!     (i.e., the ones used for parallel LLVM work and parallel rustc threads).
//!     See also ["Rust Compiler Development Guide: Parallel Compilation"]
//!     and [this comment][rustc-codegen] in rust-lang/rust.
//!
//! ["Rust Compiler Development Guide: Parallel Compilation"]: https://rustc-dev-guide.rust-lang.org/parallel-rustc.html
//! [rustc-codegen]: https://github.com/rust-lang/rust/blob/5423745db8b434fcde54888b35f518f00cce00e4/compiler/rustc_codegen_ssa/src/back/write.rs#L1204-L1217
//! [jobserver]: https://docs.rs/jobserver
//! [POSIX jobserver]: https://www.gnu.org/software/make/manual/html_node/POSIX-Jobserver.html
//! [`push`]: Queue::push
//! [`push_bounded`]: Queue::push_bounded

mod job;
mod job_state;

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, Scope};
use std::time::Duration;
use std::{env, io};

use anyhow::{Context as _, format_err};
use cargo_util::collections::{HashMap, HashSet};
use cargo_util_schemas::manifest::TomlDebugInfo;
use cargo_util_terminal::Shell;
use jobserver::{Acquired, HelperThread};
use semver::Version;
use tracing::{debug, trace};

use super::BuildContext;
use super::BuildRunner;
use super::CompileMode;
use super::Unit;
use super::UnitIndex;
use super::custom_build::Severity;
use super::timings::SectionTiming;
use super::timings::Timings;
use crate::compiler::descriptive_pkg_name;
use crate::compiler::future_incompat::{self, FutureBreakageItem, FutureIncompatReportPackage};
use crate::context::WarningHandling;
use crate::diagnostics::GlobalDiagnosticStats;
use crate::diagnostics::rules::unused_dependencies;
use crate::resolver::ResolveBehavior;
use crate::util::CargoResult;
use crate::util::diagnostic_server::{self, DiagnosticPrinter};
use crate::util::errors::AlreadyPrintedError;
use crate::util::interning::InternedString;
use crate::util::log_message::LogMessage;
use crate::util::machine_message::{self, Message as _};
use crate::util::{self, internal};
use crate::util::{DependencyQueue, GlobalContext, Progress, ProgressStyle, Queue};
use crate::workspace::{PackageId, TargetKind};

pub use self::job::Freshness::{self, Dirty, Fresh};
pub use self::job::{Job, Work};
pub use self::job_state::JobState;

/// This structure is backed by the `DependencyQueue` type and manages the
/// queueing of compilation steps for each package. Packages enqueue units of
/// work and then later on the entire graph is converted to `DrainState` and
/// executed.
pub struct JobQueue<'gctx> {
    queue: DependencyQueue<Unit, Artifact, Job>,
    counts: HashMap<PackageId, usize>,
    timings: Timings<'gctx>,
}

/// This structure is backed by the `DependencyQueue` type and manages the
/// actual compilation step of each package. Packages enqueue units of work and
/// then later on the entire graph is processed and compiled.
///
/// It is created from `JobQueue` when we have fully assembled the crate graph
/// (i.e., all package dependencies are known).
struct DrainState<'gctx> {
    // This is the length of the DependencyQueue when starting out
    total_units: usize,

    queue: DependencyQueue<Unit, Artifact, Job>,
    messages: Arc<Queue<Message>>,
    /// Diagnostic deduplication support.
    diag_dedupe: DiagDedupe<'gctx>,
    /// Count of warnings, used to print a summary after the job succeeds
    warning_count: HashMap<JobId, WarningCount>,
    active: HashMap<JobId, Unit>,
    compiled: HashSet<PackageId>,
    documented: HashSet<PackageId>,
    scraped: HashSet<PackageId>,
    counts: HashMap<PackageId, usize>,
    progress: Progress<'gctx>,
    next_id: u32,
    timings: Timings<'gctx>,

    /// Map from unit index to unit, for looking up dependency information.
    index_to_unit: HashMap<UnitIndex, Unit>,

    /// Tokens that are currently owned by this Cargo, and may be "associated"
    /// with a rustc process. They may also be unused, though if so will be
    /// dropped on the next loop iteration.
    ///
    /// Note that the length of this may be zero, but we will still spawn work,
    /// as we share the implicit token given to this Cargo process with a
    /// single rustc process.
    tokens: Vec<Acquired>,

    /// The list of jobs that we have not yet started executing, but have
    /// retrieved from the `queue`. We eagerly pull jobs off the main queue to
    /// allow us to request jobserver tokens pretty early.
    ///
    /// Invariant: sorted ascending by priority `(dirty, weight, tiebreak)`,
    /// so the BACK is the highest-priority pending job and spawning pops
    /// from the back. The ready heap in `DependencyQueue` pops descending
    /// (greatest first), so each drained batch is re-sorted on insert into
    /// the pending queue (see `spawn_work_if_possible`); leftover jobs from
    /// a token-limited drain keep their sorted position relative to a
    /// later batch, so spawn order is always global priority order.
    pending_queue: Vec<(Unit, Job, (bool, usize, usize))>,
    print: DiagnosticPrinter<'gctx>,

    /// How many jobs we've finished
    finished: usize,
    per_package_future_incompat_reports: Vec<FutureIncompatReportPackage>,

    object_storage_outputs: BTreeSet<String>,

    /// Jobs whose main work has finished (and unblocked their dependents)
    /// but whose post-finish work is still running. The drain loop does not
    /// exit while this is non-empty, so post-finish work (such as
    /// shared-storage deduplication) completes before the build manifest
    /// is saved.
    pending_post_finish: HashSet<JobId>,

    /// Number of units restored from the shared CAS during this build.
    cache_restored: usize,

    /// Number of units that skipped rustc via `.rmeta` early cutoff.
    cache_cutoff: usize,
}

/// Count of warnings, used to print a summary after the job succeeds
#[derive(Default, Clone)]
pub struct WarningCount {
    /// total number of warnings
    pub total: usize,
    /// number of lint warnings
    pub lints: usize,
    /// number of warnings that were suppressed because they
    /// were duplicates of a previous warning
    pub duplicates: usize,
    /// number of fixable warnings set to `NotAllowed`
    /// if any errors have been seen for the current
    /// target
    pub fixable: FixableWarnings,
    /// if any errors have been seen for the current
    /// target
    pub supplanted_by_errors: bool,
}

impl WarningCount {
    /// If an error is seen this should be called
    /// to set `fixable` to `NotAllowed`
    fn disallow_fixable(&mut self) {
        self.fixable = FixableWarnings::NotAllowed;
    }

    /// Checks fixable if warnings are allowed
    /// fixable warnings are allowed if no
    /// errors have been seen for the current
    /// target. If an error was seen `fixable`
    /// will be `NotAllowed`.
    fn fixable_allowed(&self) -> bool {
        match &self.fixable {
            FixableWarnings::NotAllowed => false,
            _ => true,
        }
    }
}

/// Used to keep track of how many fixable warnings there are
/// and if fixable warnings are allowed
#[derive(Default, Copy, Clone)]
pub enum FixableWarnings {
    NotAllowed,
    #[default]
    Zero,
    Positive(usize),
}

pub struct ErrorsDuringDrain {
    pub count: usize,
}

struct ErrorToHandle {
    error: anyhow::Error,

    /// This field is true for "interesting" errors and false for "mundane"
    /// errors. If false, we print the above error only if it's the first one
    /// encountered so far while draining the job queue.
    ///
    /// At most places that an error is propagated, we set this to false to
    /// avoid scenarios where Cargo might end up spewing tons of redundant error
    /// messages. For example if an i/o stream got closed somewhere, we don't
    /// care about individually reporting every thread that it broke; just the
    /// first is enough.
    ///
    /// The exception where `print_always` is true is that we do report every
    /// instance of a rustc invocation that failed with diagnostics. This
    /// corresponds to errors from `Message::Finish`.
    print_always: bool,
}

impl<E> From<E> for ErrorToHandle
where
    anyhow::Error: From<E>,
{
    fn from(error: E) -> Self {
        ErrorToHandle {
            error: anyhow::Error::from(error),
            print_always: false,
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct JobId(pub u32);

impl std::fmt::Display for JobId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Handler for deduplicating diagnostics.
struct DiagDedupe<'gctx> {
    seen: RefCell<HashSet<u64>>,
    gctx: &'gctx GlobalContext,
}

impl<'gctx> DiagDedupe<'gctx> {
    fn new(gctx: &'gctx GlobalContext) -> Self {
        DiagDedupe {
            seen: RefCell::new(HashSet::default()),
            gctx,
        }
    }

    /// Emits a diagnostic message.
    ///
    /// Returns `true` if the message was emitted, or `false` if it was
    /// suppressed for being a duplicate.
    fn emit_diag(&self, diag: &str) -> CargoResult<bool> {
        let h = util::hash_u64(diag);
        if !self.seen.borrow_mut().insert(h) {
            return Ok(false);
        }
        let mut shell = self.gctx.shell();
        shell.print_ansi_stderr(diag.as_bytes())?;
        shell.err().write_all(b"\n")?;
        Ok(true)
    }
}

/// Possible artifacts that can be produced by compilations, used as edge values
/// in the dependency graph.
///
/// As edge values we can have multiple kinds of edges depending on one node,
/// for example some units may only depend on the metadata for an rlib while
/// others depend on the full rlib. This `Artifact` enum is used to distinguish
/// this case and track the progress of compilations as they proceed.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
enum Artifact {
    /// A generic placeholder for "depends on everything run by a step" and
    /// means that we can't start the next compilation until the previous has
    /// finished entirely.
    All,

    /// A node indicating that we only depend on the metadata of a compilation,
    /// but the compilation is typically also producing an rlib. We can start
    /// our step, however, before the full rlib is available.
    Metadata,
}

enum Message {
    Run(JobId, String),
    Stdout(String),
    Stderr(String),

    // This is for general stderr output from subprocesses
    Diagnostic {
        id: JobId,
        level: String,
        diag: String,
        lint: bool,
        fixable: bool,
    },
    // This handles duplicate output that is suppressed, for showing
    // only a count of duplicate messages instead
    WarningCount {
        id: JobId,
        lint: bool,
        emitted: bool,
        fixable: bool,
    },
    // This is for warnings generated by Cargo's interpretation of the
    // subprocess output, e.g. scrape-examples prints a warning if a
    // unit fails to be scraped
    Warning {
        id: JobId,
        warning: String,
    },

    FixDiagnostic(diagnostic_server::Message),
    Token(io::Result<Acquired>),
    Finish(JobId, Artifact, CargoResult<()>),
    FutureIncompatReport(JobId, Vec<FutureBreakageItem>),
    SectionTiming(JobId, SectionTiming),
    /// Peak resident set size (in bytes) of a unit's process, for `--timings`.
    PeakMemory(JobId, u64),
    UnusedExterns(JobId, std::collections::BTreeSet<InternedString>),
    ObjectStorageOutput(String),
    /// A unit was restored from the shared CAS instead of running rustc.
    UnitCacheHit(JobId, String),
    /// A unit skipped rustc via `.rmeta` early cutoff and replayed instead.
    UnitCutoff(JobId),
    /// A job is about to run post-finish work after its `Finish(All)`
    /// message. Sent before `Finish(All)` so the coordinator never observes
    /// an empty active set while post-finish work is still outstanding.
    PostFinishPending(JobId),
    /// A job's post-finish work has completed.
    PostFinishDone(JobId),
}

/// Total size in bytes of all files under `path` (0 if missing/unreadable).
fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    for entry in walkdir::WalkDir::new(path).into_iter().flatten() {
        if entry.file_type().is_file() {
            total += entry.metadata().map(|m| m.len()).unwrap_or(0);
        }
    }
    total
}

/// Rough relative cost of building a unit, used as the base weight for
/// critical-path scheduling in [`DependencyQueue`]. Units that block many
/// dependents (build script runs, proc-macros, libraries) are weighted
/// highest so they start as early as possible; leaf work (bins, checks,
/// doctests) is weighted lowest. Historical durations from previous builds
/// could refine this later.
fn unit_cost(unit: &Unit) -> usize {
    if unit.mode.is_run_custom_build() {
        // Build script executions are barriers for every unit in the
        // package (and, via `links`, for dependents).
        return 1000;
    }
    if unit.target.is_custom_build() {
        return 800;
    }
    if unit.target.proc_macro() {
        return 900;
    }
    match unit.mode {
        CompileMode::Build => {
            if unit.target.is_lib() {
                300
            } else {
                150
            }
        }
        CompileMode::Check { .. } => 100,
        CompileMode::Test => 200,
        CompileMode::Doc { .. } => 400,
        CompileMode::Docscrape => 250,
        CompileMode::Doctest => 50,
        CompileMode::RunCustomBuild => 1000,
    }
}

impl<'gctx> JobQueue<'gctx> {
    pub fn new(bcx: &BuildContext<'_, 'gctx>) -> JobQueue<'gctx> {
        JobQueue {
            queue: DependencyQueue::new(),
            counts: HashMap::default(),
            timings: Timings::new(bcx),
        }
    }

    pub fn enqueue(
        &mut self,
        build_runner: &BuildRunner<'_, 'gctx>,
        unit: &Unit,
        job: Job,
    ) -> CargoResult<()> {
        let dependencies = build_runner.unit_deps(unit);
        let mut queue_deps = dependencies
            .iter()
            .filter(|dep| {
                // Binaries aren't actually needed to *compile* tests, just to run
                // them, so we don't include this dependency edge in the job graph.
                // But we shouldn't filter out dependencies being scraped for Rustdoc.
                (!dep.unit.target.is_test() && !dep.unit.target.is_bin())
                    || dep.unit.artifact.is_true()
                    || dep.unit.mode.is_doc_scrape()
            })
            .map(|dep| {
                // Handle the case here where our `unit -> dep` dependency may
                // only require the metadata, not the full compilation to
                // finish. Use the tables in `build_runner` to figure out what
                // kind of artifact is associated with this dependency.
                let artifact = if build_runner.only_requires_rmeta(unit, &dep.unit) {
                    Artifact::Metadata
                } else {
                    Artifact::All
                };
                (dep.unit.clone(), artifact)
            })
            .collect::<HashMap<_, _>>();

        // Early-cutoff gate jobs must wait for their dependencies' *full*
        // completion, not just their `.rmeta`: the gate compares the dep's
        // newly computed API hash, which is only final once the dep's
        // rustc invocation has finished (and its post-exec API hash
        // computation, which uses the fresh dep-info, has run).
        if job.has_early_cutoff() {
            for artifact in queue_deps.values_mut() {
                *artifact = Artifact::All;
            }
        }

        // This is somewhat tricky, but we may need to synthesize some
        // dependencies for this target if it requires full upstream
        // compilations to have completed. Because of pipelining, some
        // dependency edges may be `Metadata` due to the above clause (as
        // opposed to everything being `All`). For example consider:
        //
        //    a (binary)
        //    └ b (lib)
        //        └ c (lib)
        //
        // Here the dependency edge from B to C will be `Metadata`, and the
        // dependency edge from A to B will be `All`. For A to be compiled,
        // however, it currently actually needs the full rlib of C. This means
        // that we need to synthesize a dependency edge for the dependency graph
        // from A to C. That's done here.
        //
        // This will walk all dependencies of the current target, and if any of
        // *their* dependencies are `Metadata` then we depend on the `All` of
        // the target as well. This should ensure that edges changed to
        // `Metadata` propagate upwards `All` dependencies to anything that
        // transitively contains the `Metadata` edge.
        if unit.requires_upstream_objects() {
            for dep in dependencies {
                depend_on_deps_of_deps(build_runner, &mut queue_deps, dep.unit.clone());
            }

            fn depend_on_deps_of_deps(
                build_runner: &BuildRunner<'_, '_>,
                deps: &mut HashMap<Unit, Artifact>,
                unit: Unit,
            ) {
                for dep in build_runner.unit_deps(&unit) {
                    if deps.insert(dep.unit.clone(), Artifact::All).is_none() {
                        depend_on_deps_of_deps(build_runner, deps, dep.unit.clone());
                    }
                }
            }
        }

        // Freshness tier: a dirty job does real work (typically a rustc
        // invocation), while a fresh job is a near-noop. Keying the queue
        // by (dirty, weight, tiebreak) ensures a dirty-ready job is never
        // starved behind a fresh-ready one with a larger static cost
        // (e.g. a 1000-cost fresh build-script run vs a 300-cost dirty
        // lib on the critical path). Early-cutoff gate jobs are constructed
        // fresh but compile for real on an API-hash miss, so they tier as
        // dirty too. The tiebreak is the unit's index, lower first — a
        // deterministic replacement for the old hash-iteration-dependent
        // order among equal weights.
        let dirty = !job.freshness().is_fresh() || job.has_early_cutoff();
        let tiebreak = build_runner
            .bcx
            .unit_to_index
            .get(unit)
            .map(|index| index.0 as usize)
            .unwrap_or(usize::MAX);
        self.queue.queue(
            unit.clone(),
            job,
            queue_deps,
            unit_cost(unit),
            dirty,
            tiebreak,
        );
        *self.counts.entry(unit.pkg.package_id()).or_insert(0) += 1;
        Ok(())
    }

    /// Executes all jobs necessary to build the dependency graph.
    ///
    /// This function will spawn off `config.jobs()` workers to build all of the
    /// necessary dependencies, in order. Freshness is propagated as far as
    /// possible along each dependency chain.
    #[tracing::instrument(skip_all)]
    pub fn execute(mut self, build_runner: &mut BuildRunner<'_, '_>) -> CargoResult<()> {
        self.queue.queue_finished();

        let progress =
            Progress::with_style("Building", ProgressStyle::Ratio, build_runner.bcx.gctx);
        let state = DrainState {
            total_units: self.queue.len(),
            queue: self.queue,
            // 100 here is somewhat arbitrary. It is a few screenfulls of
            // output, and hopefully at most a few megabytes of memory for
            // typical messages. If you change this, please update the test
            // caching_large_output, too.
            messages: Arc::new(Queue::new(100)),
            diag_dedupe: DiagDedupe::new(build_runner.bcx.gctx),
            warning_count: HashMap::default(),
            active: HashMap::default(),
            compiled: HashSet::default(),
            documented: HashSet::default(),
            scraped: HashSet::default(),
            counts: self.counts,
            progress,
            next_id: 0,
            timings: self.timings,
            index_to_unit: build_runner
                .bcx
                .unit_to_index
                .iter()
                .map(|(unit, &index)| (index, unit.clone()))
                .collect(),
            tokens: Vec::new(),
            pending_queue: Vec::new(),
            print: DiagnosticPrinter::new(
                build_runner.bcx.gctx,
                &build_runner.bcx.rustc().workspace_wrapper,
            ),
            finished: 0,
            per_package_future_incompat_reports: Vec::new(),
            object_storage_outputs: build_runner.object_storage_outputs.clone(),
            pending_post_finish: HashSet::default(),
            cache_restored: 0,
            cache_cutoff: 0,
        };

        // Create a helper thread for acquiring jobserver tokens
        let messages = state.messages.clone();
        let helper = build_runner
            .jobserver
            .clone()
            .into_helper_thread(move |token| {
                messages.push(Message::Token(token));
            })
            .context("failed to create helper thread for jobserver management")?;

        // Create a helper thread to manage the diagnostics for rustfix if
        // necessary.
        let messages = state.messages.clone();
        // It is important that this uses `push` instead of `push_bounded` for
        // now. If someone wants to fix this to be bounded, the `drop`
        // implementation needs to be changed to avoid possible deadlocks.
        let _diagnostic_server = build_runner
            .bcx
            .build_config
            .rustfix_diagnostic_server
            .borrow_mut()
            .take()
            .map(move |srv| srv.start(move |msg| messages.push(Message::FixDiagnostic(msg))));

        thread::scope(move |scope| {
            let (result,) = state.drain_the_queue(build_runner, scope, &helper);
            result
        })
    }
}

impl<'gctx> DrainState<'gctx> {
    fn spawn_work_if_possible<'s>(
        &mut self,
        build_runner: &mut BuildRunner<'_, '_>,
        jobserver_helper: &HelperThread,
        scope: &'s Scope<'s, '_>,
    ) -> CargoResult<()> {
        // Dequeue as much work as we can, learning about everything
        // possible that can run. Note that this is also the point where we
        // start requesting job tokens. Each job after the first needs to
        // request a token.
        while let Some((unit, job, priority)) = self.queue.dequeue() {
            // `dequeue` pops the ready heap greatest-first (dirty tier, then
            // critical-path weight, then tiebreak), i.e. DESCENDING. Insert
            // each job at its sorted position so `pending_queue` stays
            // ASCENDING with the highest-priority job at the back, ready to
            // `pop()`. This is the same sorted insert the pre-heap code used;
            // the heap removed the O(V) scan per dequeue, and this insert is
            // O(P) per job over the small ready window P, not the full graph.
            let idx = self
                .pending_queue
                .partition_point(|&(_, _, p)| p <= priority);
            self.pending_queue.insert(idx, (unit, job, priority));
            if self.active.len() + self.pending_queue.len() > 1 {
                jobserver_helper.request_token();
            }
        }

        // Now that we've learned of all possible work that we can execute
        // try to spawn it so long as we've got a jobserver token which says
        // we're able to perform some parallel work.
        // Invariant (see the insert above): `pending_queue` is sorted
        // ascending by priority (dirty tier, weight, tiebreak), so removing
        // from the back spawns the highest-priority pending job first —
        // including leftovers from a previous token-limited drain, which
        // keep their sorted position relative to newly-ready work.
        while self.has_extra_tokens() && !self.pending_queue.is_empty() {
            let (unit, job, _) = self.pending_queue.pop().unwrap();
            *self.counts.get_mut(&unit.pkg.package_id()).unwrap() -= 1;
            // Print out some nice progress information.
            // NOTE: An error here will drop the job without starting it.
            // That should be OK, since we want to exit as soon as
            // possible during an error.
            let restored = job.restored_from_cas();
            self.note_working_on(
                build_runner.bcx.gctx,
                build_runner.bcx.ws.root(),
                &unit,
                job.freshness(),
                restored,
            )?;
            self.run(&unit, job, build_runner, scope);
        }

        Ok(())
    }

    fn has_extra_tokens(&self) -> bool {
        self.active.len() < self.tokens.len() + 1
    }

    fn handle_event(
        &mut self,
        build_runner: &mut BuildRunner<'_, '_>,
        event: Message,
    ) -> Result<(), ErrorToHandle> {
        let warning_handling = build_runner.bcx.gctx.warning_handling()?;
        match event {
            Message::Run(id, cmd) => {
                build_runner
                    .bcx
                    .gctx
                    .shell()
                    .verbose(|c| c.status("Running", &cmd))?;
                self.timings
                    .unit_start(build_runner, id, self.active[&id].clone());
            }
            Message::Stdout(out) => {
                writeln!(build_runner.bcx.gctx.shell().out(), "{}", out)?;
            }
            Message::Stderr(err) => {
                let mut shell = build_runner.bcx.gctx.shell();
                shell.print_ansi_stderr(err.as_bytes())?;
                shell.err().write_all(b"\n")?;
            }
            Message::Diagnostic {
                id,
                level,
                diag,
                lint,
                fixable,
            } => {
                let emitted = self.diag_dedupe.emit_diag(&diag)?;
                if level == "warning" {
                    self.bump_warning_count(id, lint, emitted, fixable);
                }
                if level == "error" {
                    let count = self.warning_count.entry(id).or_default();
                    // If there is an error, the `cargo fix` message should not show
                    count.disallow_fixable();
                    // If there is an error, the default summary should be shown
                    count.supplanted_by_errors = true;
                }
            }
            Message::Warning { id, warning } => {
                build_runner.bcx.gctx.shell().warn(warning)?;
                let lint = false;
                let emitted = true;
                let fixable = false;
                self.bump_warning_count(id, lint, emitted, fixable);
            }
            Message::WarningCount {
                id,
                lint,
                emitted,
                fixable,
            } => {
                self.bump_warning_count(id, lint, emitted, fixable);
            }
            Message::FixDiagnostic(msg) => {
                self.print.print(&msg)?;
            }
            Message::Finish(id, artifact, mut result) => {
                let unit = match artifact {
                    // If `id` has completely finished we remove it
                    // from the `active` map ...
                    Artifact::All => {
                        trace!("end: {:?}", id);
                        self.finished += 1;
                        let unit = self.active.remove(&id).unwrap();
                        // An error could add an entry for a `Unit`
                        // with 0 warnings but having fixable
                        // warnings be disallowed
                        let count = self
                            .warning_count
                            .get(&id)
                            .filter(|count| 0 < count.total)
                            .cloned();
                        if let Some(count) = count {
                            let denied_warnings =
                                warning_handling == WarningHandling::Deny && 0 < count.lints;
                            self.report_warning_count(
                                build_runner,
                                &unit,
                                &count,
                                &build_runner.bcx.rustc().workspace_wrapper,
                                denied_warnings,
                            );
                            let stop_on_warnings = denied_warnings
                                && !build_runner.bcx.build_config.keep_going
                                && !count.supplanted_by_errors;
                            if stop_on_warnings {
                                result = Err(anyhow::format_err!(
                                    "warnings are denied by `build.warnings` configuration"
                                ))
                            }
                        }
                        unit
                    }
                    // ... otherwise if it hasn't finished we leave it
                    // in there as we'll get another `Finish` later on.
                    Artifact::Metadata => {
                        trace!("end (meta): {:?}", id);
                        self.active[&id].clone()
                    }
                };
                debug!("end ({:?}): {:?}", unit, result);
                match result {
                    Ok(()) => self.finish(id, &unit, artifact, build_runner)?,
                    Err(_) if build_runner.bcx.unit_can_fail_for_docscraping(&unit) => {
                        build_runner
                            .failed_scrape_units
                            .lock()
                            .unwrap()
                            .insert(build_runner.files().metadata(&unit).unit_id());
                        self.queue.finish(&unit, &artifact);
                    }
                    Err(error) => {
                        let show_warnings = true;
                        self.emit_log_messages(&unit, build_runner, show_warnings)?;
                        self.back_compat_notice(build_runner, &unit)?;
                        return Err(ErrorToHandle {
                            error,
                            print_always: true,
                        });
                    }
                }
            }
            Message::FutureIncompatReport(id, items) => {
                let unit = &self.active[&id];
                let package_id = unit.pkg.package_id();
                let is_local = unit.is_local();
                self.per_package_future_incompat_reports
                    .push(FutureIncompatReportPackage {
                        package_id,
                        is_local,
                        items,
                    });
            }
            Message::UnusedExterns(id, unused_externs) => {
                let unit = &self.active[&id];
                build_runner
                    .unused_dep_state
                    .record_unused_externs_for_unit(unit, unused_externs);
            }
            Message::Token(acquired_token) => {
                let token = acquired_token.context("failed to acquire jobserver token")?;
                self.tokens.push(token);
            }
            Message::SectionTiming(id, section) => {
                self.timings.unit_section_timing(build_runner, id, &section);
            }
            Message::PeakMemory(id, bytes) => {
                self.timings.unit_peak_memory(build_runner, id, bytes);
            }
            Message::ObjectStorageOutput(hash) => {
                self.object_storage_outputs.insert(hash);
            }
            Message::UnitCacheHit(id, key) => {
                self.cache_restored += 1;
                if let Some(logger) = build_runner.bcx.logger {
                    let unit = &self.active[&id];
                    let index = build_runner.bcx.unit_to_index[unit];
                    logger.log(LogMessage::UnitCacheHit { index, key });
                }
            }
            Message::UnitCutoff(id) => {
                self.cache_cutoff += 1;
                let unit = self.active[&id].clone();
                build_runner.bcx.gctx.shell().verbose(|shell| {
                    shell.status_with_color(
                        "Cutoff",
                        &unit.pkg,
                        &cargo_util_terminal::style::DEP_NORMAL,
                    )
                })?;
            }
            Message::PostFinishPending(id) => {
                self.pending_post_finish.insert(id);
            }
            Message::PostFinishDone(id) => {
                self.pending_post_finish.remove(&id);
            }
        }

        Ok(())
    }

    // This will also tick the progress bar as appropriate
    fn wait_for_events(&mut self) -> Vec<Message> {
        // Drain all events at once to avoid displaying the progress bar
        // unnecessarily. If there's no events we actually block waiting for
        // an event, but we keep a "heartbeat" going to allow `record_cpu`
        // to run above to calculate CPU usage over time. To do this we
        // listen for a message with a timeout, and on timeout we run the
        // previous parts of the loop again.
        let mut events = self.messages.try_pop_all();
        if events.is_empty() {
            loop {
                self.tick_progress();
                self.tokens.truncate(self.active.len().saturating_sub(1));
                match self.messages.pop(Duration::from_millis(500)) {
                    Some(message) => {
                        events.push(message);
                        break;
                    }
                    None => continue,
                }
            }
        }
        events
    }

    /// This is the "main" loop, where Cargo does all work to run the
    /// compiler.
    ///
    /// This returns a tuple of `Result` to prevent the use of `?` on
    /// `Result` types because it is important for the loop to
    /// carefully handle errors.
    fn drain_the_queue<'s>(
        mut self,
        build_runner: &mut BuildRunner<'_, '_>,
        scope: &'s Scope<'s, '_>,
        jobserver_helper: &HelperThread,
    ) -> (Result<(), anyhow::Error>,) {
        trace!("queue: {:#?}", self.queue);

        // Iteratively execute the entire dependency graph. Each turn of the
        // loop starts out by scheduling as much work as possible (up to the
        // maximum number of parallel jobs we have tokens for). A local queue
        // is maintained separately from the main dependency queue as one
        // dequeue may actually dequeue quite a bit of work (e.g., 10 binaries
        // in one package).
        //
        // After a job has finished we update our internal state if it was
        // successful and otherwise wait for pending work to finish if it failed
        // and then immediately return (or keep going, if requested by the build
        // config).
        let mut errors = ErrorsDuringDrain { count: 0 };
        // CAUTION! Do not use `?` or break out of the loop early. Every error
        // must be handled in such a way that the loop is still allowed to
        // drain event messages.
        loop {
            if errors.count == 0 || build_runner.bcx.build_config.keep_going {
                if let Err(e) = self.spawn_work_if_possible(build_runner, jobserver_helper, scope) {
                    self.handle_error(&mut build_runner.bcx.gctx.shell(), &mut errors, e);
                }
            }

            // If after all that we're not actually running anything then we're
            // done! Post-finish work (e.g. shared-storage deduplication) runs
            // after `Finish(All)` unblocks dependents, so the loop must also
            // wait for it to drain before the build manifest is saved.
            if self.active.is_empty() && self.pending_post_finish.is_empty() {
                break;
            }

            // And finally, before we block waiting for the next event, drop any
            // excess tokens we may have accidentally acquired. Due to how our
            // jobserver interface is architected we may acquire a token that we
            // don't actually use, and if this happens just relinquish it back
            // to the jobserver itself.
            for event in self.wait_for_events() {
                if let Err(event_err) = self.handle_event(build_runner, event) {
                    self.handle_error(&mut build_runner.bcx.gctx.shell(), &mut errors, event_err);
                }
            }
        }
        self.progress.clear();

        let mut global_stats = GlobalDiagnosticStats::new();
        drop(unused_dependencies::lint_build_results(
            build_runner,
            &mut global_stats,
        ));
        errors.count += global_stats.error_count();
        build_runner.compilation.lint_warning_count += global_stats.lint_warning_count();

        let profile_name = build_runner.bcx.build_config.requested_profile;
        // NOTE: this may be a bit inaccurate, since this may not display the
        // profile for what was actually built. Profile overrides can change
        // these settings, and in some cases different targets are built with
        // different profiles. To be accurate, it would need to collect a
        // list of Units built, and maybe display a list of the different
        // profiles used. However, to keep it simple and compatible with old
        // behavior, we just display what the base profile is.
        let profile = build_runner.bcx.profiles.base_profile();
        let mut opt_type = String::from(if profile.opt_level.as_str() == "0" {
            "unoptimized"
        } else {
            "optimized"
        });
        opt_type += match profile.debuginfo.into_inner() {
            TomlDebugInfo::Full => " + full debuginfo",
            TomlDebugInfo::Limited
            | TomlDebugInfo::LineTablesOnly
            | TomlDebugInfo::LineDirectivesOnly => " + partial debuginfo",
            TomlDebugInfo::None => "",
        };

        let time_elapsed = util::elapsed(build_runner.bcx.gctx.invocation_instant().elapsed());
        if let Err(e) = self
            .timings
            .finished(build_runner, &errors.to_error())
            .context("failed to render timing report")
        {
            self.handle_error(&mut build_runner.bcx.gctx.shell(), &mut errors, e);
        }
        if errors.count == 0
            && self.queue.is_empty()
            && self.pending_queue.is_empty()
            && self.pending_post_finish.is_empty()
            && let Some(storage) = build_runner.files().shared_storage()
        {
            if let Err(err) = storage.save_build_outputs(&self.object_storage_outputs) {
                debug!(?err, "failed to save object storage outputs");
            }
        }
        if build_runner.bcx.build_config.emit_json() {
            let mut shell = build_runner.bcx.gctx.shell();
            let msg = machine_message::BuildFinished {
                success: errors.count == 0,
            }
            .to_json_string();
            if let Err(e) = writeln!(shell.out(), "{}", msg) {
                self.handle_error(&mut shell, &mut errors, e);
            }
        }

        if let Some(error) = errors.to_error() {
            // Any errors up to this point have already been printed via the
            // `display_error` inside `handle_error`.
            (Err(anyhow::Error::new(AlreadyPrintedError::new(error))),)
        } else if self.queue.is_empty() && self.pending_queue.is_empty() {
            let profile_link = build_runner.bcx.gctx.shell().err_hyperlink(
                "https://doc.rust-lang.org/cargo/reference/profiles.html#default-profiles",
            );
            let mut notes: Vec<String> = Vec::new();
            if self.cache_restored > 0 {
                notes.push(format!("{} restored from cache", self.cache_restored));
            }
            if self.cache_cutoff > 0 {
                notes.push(format!("{} cut off", self.cache_cutoff));
            }
            let ephemeral = build_runner.bcx.ws.is_ephemeral_build_dir();
            // Thin footprint receipt: verbose builds only, and only when
            // thin pruning was explicitly requested (`--thin`/`build.thin`)
            // or the branded `crqgo` UI is active. This keeps legacy
            // `cargo` rendering byte-identical for default-thin builds.
            let explicit_thin = build_runner
                .bcx
                .gctx
                .build_config()
                .map(|cfg| cfg.thin == Some(true))
                .unwrap_or(false);
            let thin_verbose = build_runner.bcx.build_config.thin
                && build_runner.bcx.gctx.shell().verbosity()
                    == cargo_util_terminal::Verbosity::Verbose
                && (explicit_thin || crate::util::is_crqgo());
            if ephemeral || thin_verbose {
                let verbose = build_runner.bcx.gctx.shell().verbosity()
                    == cargo_util_terminal::Verbosity::Verbose;
                if ephemeral && !verbose {
                    // Non-verbose receipt: skip the whole-tree size walk
                    // (pure exit latency on the ephemeral path). The size
                    // is still reported under -v, where it is paid for by
                    // an already-verbose invocation.
                    notes.push("ephemeral".to_string());
                } else {
                    let size =
                        dir_size_bytes(&build_runner.bcx.ws.build_dir().into_path_unlocked());
                    if ephemeral {
                        notes.push(format!(
                            "target {:.1}, ephemeral",
                            crate::util::HumanBytes(size)
                        ));
                    } else {
                        notes.push(format!(
                            "target {:.1}, thin-pruned",
                            crate::util::HumanBytes(size)
                        ));
                    }
                }
            }
            let cache_note = if notes.is_empty() {
                String::new()
            } else {
                format!(" ({})", notes.join(", "))
            };
            let message = format!(
                "{profile_link}`{profile_name}` profile [{opt_type}]{profile_link:#} target(s) in {time_elapsed}{cache_note}",
            );
            // It doesn't really matter if this fails.
            let _ = build_runner.bcx.gctx.shell().status("Finished", message);
            future_incompat::save_and_display_report(
                build_runner.bcx,
                &self.per_package_future_incompat_reports,
            );

            (Ok(()),)
        } else {
            debug!("queue: {:#?}", self.queue);
            (Err(internal("finished with jobs still left in the queue")),)
        }
    }

    fn handle_error(
        &mut self,
        shell: &mut Shell,
        err_state: &mut ErrorsDuringDrain,
        new_err: impl Into<ErrorToHandle>,
    ) {
        let new_err = new_err.into();
        if new_err.print_always || err_state.count == 0 {
            crate::display_error(&new_err.error, shell);
            if err_state.count == 0 && !self.active.is_empty() {
                self.progress.indicate_error();
                let _ = shell.warn("build failed, waiting for other jobs to finish...");
            }
            err_state.count += 1;
        } else {
            tracing::warn!("{:?}", new_err.error);
        }
    }

    // This also records CPU usage and marks concurrency; we roughly want to do
    // this as often as we spin on the events receiver (at least every 500ms or
    // so).
    fn tick_progress(&mut self) {
        // Record some timing information if `--timings` is enabled, and
        // this'll end up being a noop if we're not recording this
        // information.
        self.timings.record_cpu();

        let active_names = self
            .active
            .values()
            .map(|u| self.name_for_progress(u))
            .collect::<Vec<_>>();
        let mut status_text = format!(": {}", active_names.join(", "));
        if self.cache_restored > 0 {
            status_text.push_str(&format!(" · {} restored", self.cache_restored));
        }
        let _ = self
            .progress
            .tick_now(self.finished, self.total_units, &status_text);
    }

    fn name_for_progress(&self, unit: &Unit) -> String {
        let pkg_name = unit.pkg.name();
        let target_name = unit.target.name();
        match unit.mode {
            CompileMode::Doc { .. } => format!("{}(doc)", pkg_name),
            CompileMode::RunCustomBuild => format!("{}(build)", pkg_name),
            CompileMode::Test | CompileMode::Check { test: true } => match unit.target.kind() {
                TargetKind::Lib(_) => format!("{}(test)", target_name),
                TargetKind::CustomBuild => panic!("cannot test build script"),
                TargetKind::Bin => format!("{}(bin test)", target_name),
                TargetKind::Test => format!("{}(test)", target_name),
                TargetKind::Bench => format!("{}(bench)", target_name),
                TargetKind::ExampleBin | TargetKind::ExampleLib(_) => {
                    format!("{}(example test)", target_name)
                }
            },
            _ => match unit.target.kind() {
                TargetKind::Lib(_) => pkg_name.to_string(),
                TargetKind::CustomBuild => format!("{}(build.rs)", pkg_name),
                TargetKind::Bin => format!("{}(bin)", target_name),
                TargetKind::Test => format!("{}(test)", target_name),
                TargetKind::Bench => format!("{}(bench)", target_name),
                TargetKind::ExampleBin | TargetKind::ExampleLib(_) => {
                    format!("{}(example)", target_name)
                }
            },
        }
    }

    /// Executes a job.
    ///
    /// Fresh jobs block until finished (which should be very fast!), Dirty
    /// jobs will spawn a thread in the background and return immediately.
    fn run<'s>(
        &mut self,
        unit: &Unit,
        job: Job,
        build_runner: &BuildRunner<'_, '_>,
        scope: &'s Scope<'s, '_>,
    ) {
        let id = JobId(self.next_id);
        self.next_id = self.next_id.checked_add(1).unwrap();

        debug!("start {}: {:?}", id, unit);

        assert!(self.active.insert(id, unit.clone()).is_none());

        let messages = self.messages.clone();
        // Jobs with post-finish work run on a spawned thread even when fresh,
        // so that the coordinator is not blocked by post-finish work (such as
        // shared-storage deduplication) running inline. Early-cutoff jobs
        // also spawn a thread, because their gate may fall back to running
        // rustc, which must not block the coordinator.
        let is_fresh =
            job.freshness().is_fresh() && !job.has_post_finish() && !job.has_early_cutoff();
        let rmeta_required = build_runner.rmeta_required(unit);
        let lock_manager = build_runner.lock_manager.clone();
        let warning_handling = build_runner.bcx.gctx.warning_handling().unwrap_or_default();

        let doit = move |diag_dedupe| {
            let state = JobState::new(
                id,
                messages,
                diag_dedupe,
                rmeta_required,
                lock_manager,
                warning_handling,
            );
            state.run_to_finish(job);
        };

        match is_fresh {
            true => {
                // Running a fresh job on the same thread is often much faster than spawning a new
                // thread to run the job.
                doit(Some(&self.diag_dedupe));
            }
            false => {
                scope.spawn(move || doit(None));
            }
        }
    }

    fn emit_log_messages(
        &self,
        unit: &Unit,
        build_runner: &mut BuildRunner<'_, '_>,
        show_warnings: bool,
    ) -> CargoResult<()> {
        let outputs = build_runner.build_script_outputs.lock().unwrap();
        let Some(metadata_vec) = build_runner.find_build_script_metadatas(unit) else {
            return Ok(());
        };
        let bcx = &mut build_runner.bcx;
        for metadata in metadata_vec {
            if let Some(output) = outputs.get(metadata) {
                if !output.log_messages.is_empty()
                    && (show_warnings
                        || output
                            .log_messages
                            .iter()
                            .any(|(severity, _)| *severity == Severity::Error))
                {
                    let msg_with_package =
                        |msg: &str| format!("{}@{}: {}", unit.pkg.name(), unit.pkg.version(), msg);

                    for (severity, message) in output.log_messages.iter() {
                        match severity {
                            Severity::Error => {
                                bcx.gctx.shell().error(msg_with_package(message))?;
                            }
                            Severity::Warning => {
                                bcx.gctx.shell().warn(msg_with_package(message))?;
                            }
                        }
                    }
                }
            }
        }

        Ok(())
    }

    fn bump_warning_count(&mut self, id: JobId, lint: bool, emitted: bool, fixable: bool) {
        let count = self.warning_count.entry(id).or_default();
        count.total += 1;
        if lint {
            let unit = self.active.get(&id).unwrap();
            // If this is an upstream dep but we *do* want warnings, make sure that they
            // don't fail compilation.
            if unit.is_local() {
                count.lints += 1;
            }
        }
        if !emitted {
            count.duplicates += 1;
        // Don't add to fixable if it's already been emitted
        } else if fixable {
            // Do not add anything to the fixable warning count if
            // is `NotAllowed` since that indicates there was an
            // error while building this `Unit`
            if count.fixable_allowed() {
                count.fixable = match count.fixable {
                    FixableWarnings::NotAllowed => FixableWarnings::NotAllowed,
                    FixableWarnings::Zero => FixableWarnings::Positive(1),
                    FixableWarnings::Positive(fixable) => FixableWarnings::Positive(fixable + 1),
                };
            }
        }
    }

    /// Displays a final report of the warnings emitted by a particular job.
    fn report_warning_count(
        &mut self,
        runner: &mut BuildRunner<'_, '_>,
        unit: &Unit,
        count: &WarningCount,
        rustc_workspace_wrapper: &Option<PathBuf>,
        denied_warnings: bool,
    ) {
        let gctx = runner.bcx.gctx;
        runner.compilation.lint_warning_count += count.lints;
        let mut message = descriptive_pkg_name(&unit.pkg.name(), &unit.target, &unit.mode);
        message.push_str(" generated ");
        match count.total {
            1 => message.push_str("1 warning"),
            n => {
                let _ = write!(message, "{} warnings", n);
            }
        };
        match count.duplicates {
            0 => {}
            1 => message.push_str(" (1 duplicate)"),
            n => {
                let _ = write!(message, " ({} duplicates)", n);
            }
        }
        // Only show the `cargo fix` message if its a local `Unit`
        if unit.is_local() {
            // Do not show this if there are any errors or no fixable warnings
            if let FixableWarnings::Positive(fixable) = count.fixable {
                // `cargo fix` doesn't have an option for custom builds or rustdoc
                if !unit.target.is_custom_build()
                    && !unit.mode.is_doc()
                    && !unit.mode.is_doc_scrape()
                {
                    // To make sure the correct command is shown for `clippy` we
                    // check if `RUSTC_WORKSPACE_WRAPPER` is set and pointing towards
                    // `clippy-driver`.
                    let clippy = std::ffi::OsStr::new("clippy-driver");
                    let is_clippy = rustc_workspace_wrapper.as_ref().and_then(|x| x.file_stem())
                        == Some(clippy);

                    let command = if is_clippy {
                        "cargo clippy --fix"
                    } else {
                        "cargo fix"
                    };

                    let mut args =
                        format!("{} -p {}", unit.target.description_named(), unit.pkg.name());
                    if unit.mode.is_rustc_test()
                        && !(unit.target.is_test() || unit.target.is_bench())
                    {
                        args.push_str(" --tests");
                    }
                    let mut suggestions = format!("{} suggestion", fixable);
                    if fixable > 1 {
                        suggestions.push_str("s")
                    }

                    #[expect(clippy::disallowed_methods, reason = "consistency with clippy")]
                    let _ = write!(
                        message,
                        " (run `{command} --{args}{}` to apply {suggestions})",
                        if let Some(cli_lints_os) = env::var_os("CLIPPY_ARGS")
                            && let Ok(cli_lints) = cli_lints_os.into_string()
                            && is_clippy
                        {
                            // Clippy can take lints through the CLI, each lint flag is separated by "__CLIPPY_HACKERY__".
                            let cli_lints = cli_lints.replace("__CLIPPY_HACKERY__", " ");
                            let cli_lints = cli_lints.trim_ascii_end(); // Remove that last space left by __CLIPPY_HACKERY__
                            format!(" -- {cli_lints}")
                        } else {
                            "".to_owned()
                        }
                    );
                }
            }
        }
        // Errors are ignored here because it is tricky to handle them
        // correctly, and they aren't important.
        let _ = if denied_warnings {
            gctx.shell().error(message)
        } else {
            gctx.shell().warn(message)
        };
    }

    fn finish(
        &mut self,
        id: JobId,
        unit: &Unit,
        artifact: Artifact,
        build_runner: &mut BuildRunner<'_, '_>,
    ) -> CargoResult<()> {
        if unit.mode.is_run_custom_build() {
            self.emit_log_messages(
                unit,
                build_runner,
                unit.show_warnings(build_runner.bcx.gctx),
            )?;
        }
        let unblocked = self.queue.finish(unit, &artifact);
        match artifact {
            Artifact::All => self.timings.unit_finished(build_runner, id, unblocked),
            Artifact::Metadata => self
                .timings
                .unit_rmeta_finished(build_runner, id, unblocked),
        }
        Ok(())
    }

    // This isn't super trivial because we don't want to print loads and
    // loads of information to the console, but we also want to produce a
    // faithful representation of what's happening. This is somewhat nuanced
    // as a package can start compiling *very* early on because of custom
    // build commands and such.
    //
    // In general, we try to print "Compiling" for the first nontrivial task
    // run for a package, regardless of when that is. We then don't print
    // out any more information for a package after we've printed it once.
    fn note_working_on(
        &mut self,
        gctx: &GlobalContext,
        ws_root: &Path,
        unit: &Unit,
        fresh: &Freshness,
        restored: bool,
    ) -> CargoResult<()> {
        if (self.compiled.contains(&unit.pkg.package_id())
            && !unit.mode.is_doc()
            && !unit.mode.is_doc_scrape())
            || (self.documented.contains(&unit.pkg.package_id()) && unit.mode.is_doc())
            || (self.scraped.contains(&unit.pkg.package_id()) && unit.mode.is_doc_scrape())
        {
            return Ok(());
        }

        match fresh {
            // Any dirty stage which runs at least one command gets printed as
            // being a compiled package.
            Dirty(dirty_reason) => {
                if !dirty_reason.is_fresh_build() {
                    gctx.shell().verbose(|shell| {
                        dirty_reason.present_to(shell, unit, ws_root, &self.index_to_unit)
                    })?;
                }

                if unit.mode.is_doc() {
                    self.documented.insert(unit.pkg.package_id());
                    gctx.shell().status("Documenting", &unit.pkg)?;
                } else if unit.mode.is_doc_test() {
                    // Skip doc test.
                } else if unit.mode.is_doc_scrape() {
                    self.scraped.insert(unit.pkg.package_id());
                    gctx.shell().status("Scraping", &unit.pkg)?;
                } else {
                    self.compiled.insert(unit.pkg.package_id());
                    if restored {
                        gctx.shell().status_with_color(
                            "Restoring",
                            &unit.pkg,
                            &cargo_util_terminal::style::VALID,
                        )?;
                    } else if unit.mode.is_check() {
                        gctx.shell().status("Checking", &unit.pkg)?;
                    } else {
                        gctx.shell().status("Compiling", &unit.pkg)?;
                    }
                }
            }
            Fresh => {
                // If doc test are last, only print "Fresh" if nothing has been printed.
                if self.counts[&unit.pkg.package_id()] == 0
                    && !(unit.mode.is_doc_test() && self.compiled.contains(&unit.pkg.package_id()))
                {
                    self.compiled.insert(unit.pkg.package_id());
                    gctx.shell().verbose(|c| c.status("Fresh", &unit.pkg))?;
                }
            }
        }
        Ok(())
    }

    fn back_compat_notice(
        &self,
        build_runner: &BuildRunner<'_, '_>,
        unit: &Unit,
    ) -> CargoResult<()> {
        if unit.pkg.name() != "diesel"
            || unit.pkg.version() >= &Version::new(1, 4, 8)
            || build_runner.bcx.ws.resolve_behavior() == ResolveBehavior::V1
            || !unit.pkg.package_id().source_id().is_registry()
            || !unit.features.is_empty()
        {
            return Ok(());
        }
        if !build_runner
            .bcx
            .unit_graph
            .keys()
            .any(|unit| unit.pkg.name() == "diesel" && !unit.features.is_empty())
        {
            return Ok(());
        }
        build_runner.bcx.gctx.shell().note(
            "\
This error may be due to an interaction between diesel and Cargo's new
feature resolver. Try updating to diesel 1.4.8 to fix this error.
",
        )?;
        Ok(())
    }
}

impl ErrorsDuringDrain {
    fn to_error(&self) -> Option<anyhow::Error> {
        match self.count {
            0 => None,
            1 => Some(format_err!("1 job failed")),
            n => Some(format_err!("{} jobs failed", n)),
        }
    }
}

#[cfg(test)]
mod test {
    use super::DependencyQueue;

    /// Simulates `DrainState::spawn_work_if_possible`: drain the ready heap
    /// into the pending queue with the production sorted insert, then spawn
    /// (pop from the back) up to `tokens` jobs. Asserts spawn order equals
    /// dequeue priority order (dirty tier, weight desc, tiebreak asc) —
    /// across a token-limited partial drain whose leftover pending work
    /// must retain priority against newly-ready higher-priority work.
    ///
    /// The pre-fix composition (plain `push` + `pop`) spawned the batch in
    /// REVERSE priority order and left lower-priority leftovers ahead of
    /// newly-ready higher-priority jobs; this test fails on that code.
    #[test]
    fn pending_queue_spawn_order_matches_dequeue_priority() {
        // Keys 1..=5 are initially ready; 6 depends on 1 and becomes ready
        // only after 1 finishes (simulated between drains).
        let mut q: DependencyQueue<i32, (), ()> = DependencyQueue::new();
        // 1: dirty lib (weight 300+1 via 6), 2: dirty proc-macro-ish
        // (weight 900), 3: fresh build-script run (independent, weight 1000),
        // 4/5: fresh leaves
        // (weights 10/20). Weights: w6=1, w1=301, w2=900, w3=1000, w4=10, w5=20.
        // Dequeue order: 2 (dirty,900), 1 (dirty,301), 3 (fresh,1000),
        // 5 (fresh,20), 4 (fresh,10). After 1 finishes, 6 (dirty,1) also
        // outranks every fresh leftover.
        q.queue(1, (), vec![], 300, true, 1);
        q.queue(2, (), vec![], 900, true, 2);
        q.queue(3, (), vec![], 1000, false, 3);
        q.queue(4, (), vec![], 10, false, 4);
        q.queue(5, (), vec![], 20, false, 5);
        q.queue(6, (), vec![(1, ())], 1, true, 6);
        q.queue_finished();

        type Pending = Vec<(i32, (), (bool, usize, usize))>;
        fn drain_into(q: &mut DependencyQueue<i32, (), ()>, pending: &mut Pending) {
            while let Some((unit, job, priority)) = q.dequeue() {
                let idx = pending.partition_point(|&(_, _, p)| p <= priority);
                pending.insert(idx, (unit, job, priority));
            }
        }
        fn spawn(pending: &mut Pending, tokens: usize, out: &mut Vec<i32>) {
            for _ in 0..tokens {
                if let Some((unit, _, _)) = pending.pop() {
                    out.push(unit);
                }
            }
        }

        let mut pending: Pending = Vec::new();
        let mut spawned: Vec<i32> = Vec::new();

        // Batch 1 with only 2 tokens: highest priorities spawn first.
        drain_into(&mut q, &mut pending);
        spawn(&mut pending, 2, &mut spawned);
        assert_eq!(spawned, vec![2, 1]);
        // Leftovers: 3 (1000), 5 (20), 4 (10) — all fresh.
        assert_eq!(
            pending.iter().map(|(u, _, _)| *u).collect::<Vec<_>>(),
            vec![4, 5, 3]
        );

        // 1 finishes → 6 (dirty, weight 1) becomes ready. It must outrank
        // every fresh leftover despite its tiny weight.
        q.finish(&1, &());
        drain_into(&mut q, &mut pending);
        spawn(&mut pending, 2, &mut spawned);
        assert_eq!(spawned, vec![2, 1, 6, 3]);
        assert_eq!(
            pending.iter().map(|(u, _, _)| *u).collect::<Vec<_>>(),
            vec![4, 5]
        );

        // Remaining fresh work spawns in decreasing weight order.
        spawn(&mut pending, 10, &mut spawned);
        assert_eq!(spawned, vec![2, 1, 6, 3, 5, 4]);
        assert!(pending.is_empty());
    }
}
