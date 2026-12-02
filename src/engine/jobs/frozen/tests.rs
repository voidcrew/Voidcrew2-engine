use super::*;
use crate::runtime::with_test_vm;
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver};
use std::thread::ThreadId;

const WAIT: Duration = Duration::from_secs(5);

fn spec(
    run: impl FnOnce(&WorldRead<'_>, &FrozenCx<'_>) -> Result<JobOutput, String> + Send + 'static,
) -> FrozenSpec {
    FrozenSpec {
        system: "window-test",
        seed: 79,
        bytes_hint: 64,
        access: Access::new(&[Store::Globals], None),
        run: Box::new(run),
        output_hash: standard_hash,
    }
}

fn submit(jobs: &JobSystem, s: FrozenSpec) -> JobHandle {
    jobs.submit_frozen(0, s).unwrap().unwrap()
}

#[test]
fn window_recovers_from_refused_entry_and_failed_jobs() {
    with_test_vm(|vm| {
        vm.engine.jobs = JobSystem::new(2);
        let jobs = &vm.engine.jobs;
        let a = submit(jobs, spec(|_, _| panic!("frozen body")));
        let b = submit(
            jobs,
            spec(|_, cx| {
                cx.par_for(31, 3, |i, _, _| {
                    if i == 2 {
                        panic!("frozen chunk");
                    }
                });
                Ok(Box::new(()))
            }),
        );
        let busy = vm.world.globals.borrow();
        assert!(catch_unwind(AssertUnwindSafe(|| vm.advance_tick())).is_err());
        assert_eq!(jobs.status(a), Ok(JobStatus::Queued));
        drop(busy);
        vm.advance_tick();
        jobs.pump(vm);
        for (h, message) in [(a, "frozen body"), (b, "frozen chunk")] {
            assert_eq!(jobs.status(h), Ok(JobStatus::Failed));
            assert!(jobs.error(h).unwrap().unwrap().contains(message));
        }
        vm.world.globals.borrow_mut()[0] = Val::num(12.0);
        let next = submit(jobs, spec(|read, _| Ok(Box::new(read.globals()[0]))));
        vm.advance_tick();
        jobs.pump(vm);
        assert_eq!(*jobs.take_output::<Val>(next).unwrap(), Val::num(12.0));
    });
}

#[test]
fn frozen_chunks_have_fixed_streams_and_ordered_wakes() {
    let mut reference = None;
    for workers in [0, 1, 8] {
        with_test_vm(|vm| {
            vm.engine.jobs = JobSystem::new(workers);
            vm.engine.jobs.latency = Some(0);
            let jobs = &vm.engine.jobs;
            let (sent, completed) = mpsc::channel();
            let a = submit(
                jobs,
                spec(move |_, cx| {
                    // Force physical completion out of order in the threaded runs.
                    if workers > 0 {
                        completed.recv_timeout(WAIT).unwrap();
                    }
                    let slots: Vec<OnceLock<Vec<u64>>> = (0..7).map(|_| OnceLock::new()).collect();
                    cx.par_for(25, 4, |i, range, random| {
                        assert_eq!(range, i * 4..((i + 1) * 4).min(25));
                        slots[i]
                            .set(range.map(|_| random.below(1_000_000)).collect())
                            .unwrap();
                    });
                    Ok(Box::new(
                        slots
                            .into_iter()
                            .flat_map(|s| s.into_inner().unwrap())
                            .collect::<Vec<_>>(),
                    ))
                }),
            );
            let b = submit(
                jobs,
                spec(move |_, _| {
                    if workers > 0 {
                        sent.send(()).unwrap();
                    }
                    Ok(Box::new(2u64))
                }),
            );
            jobs.mark_wait(a);
            jobs.mark_wait(b);
            // A due zero-latency frozen slot must leave an early drain runnable.
            assert!(jobs.collect(0).is_empty());
            vm.advance_tick();
            let wakes = jobs.collect(1).iter().map(|e| e.handle).collect::<Vec<_>>();
            assert_eq!(wakes, [a, b]);
            let out = *jobs.take_output::<Vec<u64>>(a).unwrap();
            assert_ne!(out[0], out[4]);
            assert_eq!(reference.get_or_insert_with(|| out.clone()), &out);
        });
    }
}

#[test]
fn worker_helps_window_before_queued_detached_job() {
    with_test_vm(|vm| {
        vm.engine.jobs = JobSystem::new(1);
        let jobs = &vm.engine.jobs;
        let (started, running) = mpsc::channel();
        let (unblock, hold) = mpsc::channel();
        let detached = |run: JobFn| JobSpec {
            system: "background-test",
            seed: 0,
            deadline_tick: None,
            latency_ticks: None,
            bytes_hint: 0,
            run,
        };
        jobs.submit(
            0,
            detached(Box::new(move |_| {
                started.send(()).unwrap();
                hold.recv_timeout(WAIT).unwrap();
                Ok(Box::new(()))
            })),
        )
        .unwrap();
        running.recv_timeout(WAIT).unwrap();
        let (events, order) = mpsc::channel();
        let background = events.clone();
        jobs.submit(
            0,
            detached(Box::new(move |_| {
                background.send("background").unwrap();
                Ok(Box::new(()))
            })),
        )
        .unwrap();
        let vm_thread = thread::current().id();
        let window = submit(
            jobs,
            spec(move |_, cx| {
                unblock.send(()).unwrap();
                let (worker, ran): (_, Receiver<ThreadId>) = mpsc::channel();
                let ran = Mutex::new(ran);
                cx.par_for(2, 1, |i, _, _| {
                    if i == 0 {
                        assert_eq!(thread::current().id(), vm_thread);
                        assert_ne!(ran.lock().unwrap().recv_timeout(WAIT).unwrap(), vm_thread);
                    } else {
                        events.send("window").unwrap();
                        worker.send(thread::current().id()).unwrap();
                    }
                });
                Ok(Box::new(()))
            }),
        );
        vm.advance_tick();
        jobs.pump(vm);
        assert_eq!(jobs.status(window), Ok(JobStatus::Done));
        assert_eq!(order.recv_timeout(WAIT).unwrap(), "window");
        assert_eq!(order.recv_timeout(WAIT).unwrap(), "background");
    });
}

#[test]
fn frozen_cancel_and_free_release_declarations_and_slots() {
    let jobs = JobSystem::new(0);
    let add = || {
        submit(
            &jobs,
            FrozenSpec {
                access: Access::new(&[], Some((Store::Engine("client"), 1))),
                ..spec(|_, _| panic!("cancelled frozen job ran"))
            },
        )
    };
    let a = add();
    assert!(jobs.cancel(a).unwrap());
    let b = add();
    jobs.free(b).unwrap();
    assert!(!jobs.frozen_pending.get());
    jobs.collect(1);
    assert_eq!(jobs.status(a), Ok(JobStatus::Cancelled));
    assert!(jobs.status(b).is_err());
    assert_eq!(jobs.table.borrow().reserved, 0);
}

#[cfg(any(debug_assertions, feature = "checked-phase"))]
#[test]
fn window_admission_checks_reads_and_partition_writes_in_both_orders() {
    let jobs = JobSystem::new(0);
    let add = |reads, write| {
        jobs.submit_frozen(
            0,
            FrozenSpec {
                access: Access::new(reads, write),
                ..spec(|_, _| Ok(Box::new(())))
            },
        )
    };
    let a = add(&[], Some((Store::Engine("client"), 17)))
        .unwrap()
        .unwrap();
    assert!(add(&[], Some((Store::Engine("client"), 17))).is_err());
    let b = add(&[], Some((Store::Engine("client"), 18)))
        .unwrap()
        .unwrap();
    assert!(add(&[Store::Engine("client")], None).is_err());
    jobs.cancel(a).unwrap();
    jobs.cancel(b).unwrap();
    add(&[Store::Engine("client")], None).unwrap().unwrap();
    add(&[Store::Engine("client")], None).unwrap().unwrap();
    assert!(add(&[], Some((Store::Engine("client"), 19))).is_err());
    add(&[], Some((Store::Engine("light"), 17)))
        .unwrap()
        .unwrap();
}

#[test]
fn empty_and_single_job_tick_dispatch() {
    with_test_vm(|vm| {
        vm.engine.jobs = JobSystem::new(1);
        let jobs = &vm.engine.jobs;
        let world = vm.world.shared();
        let borrowed = vm.world.globals.borrow();
        let start = Instant::now();
        std::hint::black_box(jobs).run_window(std::hint::black_box(world));
        let empty = start.elapsed();
        drop(borrowed);
        let h = submit(jobs, spec(|read, _| Ok(Box::new(read.globals().len()))));
        let start = Instant::now();
        jobs.run_window(world);
        let trivial = start.elapsed();
        jobs.collect(1);
        assert_eq!(
            *jobs.take_output::<usize>(h).unwrap(),
            vm.world.globals.borrow().len()
        );
        println!("one empty dispatch {empty:?}, one trivial window {trivial:?} (one pool worker)");
    });
}
