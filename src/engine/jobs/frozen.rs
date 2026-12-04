//! VM-owned submissions. Only the bounded pool loan borrows a WorldRead.
use super::*;
use crate::engine::{phase::World, random::Random, world_read::WorldRead};

/// Identities shared by read declarations and partition-write declarations.
#[allow(dead_code)] // Includes stores exposed by WorldRead for later native systems.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Store {
    Objects,
    Lists,
    Tiles,
    Columns,
    Contents,
    Classes,
    Globals,
    Strings,
    Vectors,
    WorldFields,
    VarsProxies,
    Visuals,
    Engine(&'static str),
}

/// A private result belongs to its unique slot. Engine writes name one partition;
/// a read of that engine store covers all its partitions.
pub(crate) struct Access {
    #[cfg(any(debug_assertions, feature = "checked-phase"))]
    reads: &'static [Store],
    #[cfg(any(debug_assertions, feature = "checked-phase"))]
    write: Option<(Store, u64)>,
}

impl Access {
    pub(crate) fn new(reads: &'static [Store], write: Option<(Store, u64)>) -> Self {
        #[cfg(not(any(debug_assertions, feature = "checked-phase")))]
        let _ = (reads, write);
        Self {
            #[cfg(any(debug_assertions, feature = "checked-phase"))]
            reads,
            #[cfg(any(debug_assertions, feature = "checked-phase"))]
            write,
        }
    }

    #[cfg(any(debug_assertions, feature = "checked-phase"))]
    fn conflicts(&self, other: &Self) -> bool {
        let writes_read = |writer: &Self, reader: &Self| {
            writer
                .write
                .is_some_and(|(store, _)| reader.reads.contains(&store))
        };
        (self.write.is_some() && self.write == other.write)
            || writes_read(self, other)
            || writes_read(other, self)
    }
}

pub(crate) struct FrozenCx<'a> {
    pool: &'a Pool,
    seed: u64,
}

impl FrozenCx<'_> {
    /// The job owns the chunk size. Each index starts its own deterministic stream.
    pub(crate) fn par_for(
        &self,
        len: usize,
        chunk: usize,
        body: impl Fn(usize, Range<usize>, &mut Random) + Sync,
    ) {
        self.pool.par_for(Lane::Window, len, chunk, &|i, range| {
            body(i, range, &mut Random::new(self.seed, i as u64));
        });
    }
}

type FrozenFn = Box<dyn FnOnce(&WorldRead<'_>, &FrozenCx<'_>) -> Result<JobOutput, String> + Send>;
pub(crate) struct FrozenSpec {
    pub system: &'static str,
    pub seed: u64,
    pub bytes_hint: usize,
    pub access: Access,
    pub run: FrozenFn,
    pub output_hash: fn(&dyn Any) -> Option<u64>,
}

pub(super) struct FrozenWork {
    seq: u64,
    signal: Arc<Signal>,
    seed: u64,
    #[cfg(any(debug_assertions, feature = "checked-phase"))]
    access: Access,
    run: Mutex<Option<FrozenFn>>,
}

// The worker selection lock serializes opening/closing against taking more
// background work. A running detached caller can always finish its own chunks.
struct WindowPriority<'a>(&'a Pool);

impl<'a> WindowPriority<'a> {
    fn enter(pool: &'a Pool) -> Self {
        pool.queue.lock().unwrap().window_open = true;
        Self(pool)
    }
}

impl Drop for WindowPriority<'_> {
    fn drop(&mut self) {
        // Never panic in Drop: a poisoned queue lock is taken as is (see LoanGuard).
        self.0.queue.lock().unwrap_or_else(|e| e.into_inner()).window_open = false;
        self.0.ready.notify_all();
    }
}

impl JobSystem {
    pub(crate) fn submit_frozen(
        &self,
        now: u64,
        spec: FrozenSpec,
    ) -> Result<Option<JobHandle>, String> {
        let mut queue = self.frozen.borrow_mut();
        #[cfg(any(debug_assertions, feature = "checked-phase"))]
        if let Some(other) = queue.iter().find(|job| spec.access.conflicts(&job.access)) {
            return Err(format!(
                "frozen {} job conflicts with queued job {}",
                spec.system, other.seq
            ));
        }
        #[cfg(not(any(debug_assertions, feature = "checked-phase")))]
        let _ = spec.access;
        let trace = Trace {
            input: digest(spec.system.bytes().chain(spec.seed.to_le_bytes())),
            output: None,
            output_hash: spec.output_hash,
        };
        let Some((handle, seq, signal)) =
            self.reserve(now, spec.system, spec.bytes_hint, None, Lane::Window, trace)
        else {
            return Ok(None);
        };
        queue.push(FrozenWork {
            seq,
            signal,
            seed: spec.seed,
            #[cfg(any(debug_assertions, feature = "checked-phase"))]
            access: spec.access,
            run: Mutex::new(Some(spec.run)),
        });
        self.frozen_pending.set(true);
        Ok(Some(handle))
    }

    pub(crate) fn has_pending_frozen(&self) -> bool {
        self.frozen_pending.get()
    }

    /// Join a built-in system's workers inside a DM call. Queued readers still
    /// take their usual end-of-tick snapshot, after the VM resumes.
    pub(crate) fn with_frozen_world<R>(
        &self,
        world: &World,
        system: impl FnOnce(&WorldRead<'_>, &FrozenCx<'_>) -> R,
    ) -> R {
        let _priority = WindowPriority::enter(&self.pool);
        world.freeze(|_, read| system(read, &FrozenCx { pool: &self.pool, seed: 0 }))
    }

    /// Publish built-in system output under the reservation, then lend it to
    /// the disjoint connection sends. Neither needs a DM slot or pumps waiters.
    pub(crate) fn run_window<T: Sync>(
        &self,
        world: &World,
        connections: &[u64],
        workers: &LinkWorkers,
        system: impl FnOnce(&WorldRead<'_>, &FrozenCx<'_>) -> T,
        send: impl Fn(usize, &T) + Sync,
    ) {
        #[cfg(any(debug_assertions, feature = "checked-phase"))]
        {
            let queue = self.frozen.borrow();
            let mut seen = std::collections::HashSet::new();
            for &id in connections {
                assert!(seen.insert(id), "duplicate client-map partition {id}");
                let access = Access::new(&[], Some((Store::Engine("client-map"), id)));
                assert!(
                    !queue.iter().any(|job| access.conflicts(&job.access)),
                    "frozen job conflicts with client-map partition {id}"
                );
            }
        }
        let _priority = WindowPriority::enter(&self.pool);
        world.freeze(|_, read| {
            // After successful reservation: a refused boundary leaves the queue intact.
            let pool = &*self.pool;
            let published = system(read, &FrozenCx { pool, seed: 0 });
            let batch = self.frozen.take();
            self.frozen_pending.set(false);
            pool.par_for(Lane::Window, batch.len(), 1, &|i, _| {
                let work = &batch[i];
                let run = work.run.lock().unwrap().take().expect("unique frozen job");
                work.signal.started.store(true, Ordering::Release);
                let start = Instant::now();
                let cx = FrozenCx {
                    pool,
                    seed: work.seed,
                };
                let value = job_result(|| run(read, &cx));
                pool.finish(
                    &work.signal,
                    Finished {
                        value,
                        duration: start.elapsed(),
                    },
                );
            });
            self.run_link_jobs(workers, connections.len(), |i| send(i, &published));
        })
    }

    pub(super) fn cancel_work(&self, job: &Job) {
        if job.lane == Lane::Background {
            return self.pool.cancel(job.seq, &job.signal);
        }
        job.signal.cancel.store(true, Ordering::Release);
        let mut queue = self.frozen.borrow_mut();
        if let Some(i) = queue.iter().position(|work| work.seq == job.seq) {
            queue.remove(i);
            self.frozen_pending.set(!queue.is_empty());
            self.pool.finish(
                &job.signal,
                Finished {
                    value: Err("cancelled".into()),
                    duration: Duration::ZERO,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests;
