use super::*;
use std::sync::mpsc;

/// One worker guarantees progress during planet generation even when all pool
/// workers are busy. The other send partitions use the existing window lane.
/// Only the VM submits here, and each loan is joined before the next one.
#[derive(Default)]
pub(crate) struct LinkWorkers(std::cell::OnceCell<LinkWorker>);

struct LinkWorker {
    work: Option<mpsc::SyncSender<Arc<Loan>>>,
    finished: mpsc::Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl LinkWorker {
    fn start() -> Self {
        let (submit, receive) = mpsc::sync_channel::<Arc<Loan>>(1);
        let (done, finished) = mpsc::channel();
        let thread = thread::Builder::new().name("wire-send".into()).spawn(move || {
            crate::crash_record::thread_role("wire-send");
            while let Ok(loan) = receive.recv() {
                loan.help();
                if done.send(()).is_err() { break; }
            }
        }).expect("spawn wire send worker");
        Self { work: Some(submit), finished, thread: Some(thread) }
    }
}

impl Drop for LinkWorker {
    fn drop(&mut self) {
        self.work.take();
        if let Some(thread) = self.thread.take() { let _ = thread.join(); }
    }
}

impl JobSystem {
    /// Run ordered, disjoint link work on at most the configured number of
    /// workers. Zero workers is the synchronous engine configuration.
    pub(crate) fn run_link_jobs(&self, workers: &LinkWorkers, len: usize, run: impl Fn(usize) + Sync) {
        if len == 0 { return; }
        let pool = &*self.pool;
        if pool.count == 0 {
            for i in 0..len { run(i); }
            return;
        }
        let worker = workers.0.get_or_init(LinkWorker::start);
        let measure_cpu = crate::serve_samples::sampling();
        let body = |i, _| {
            let _cpu = crate::serve_samples::WorkerCpu::start(measure_cpu);
            run(i);
        };
        let chunks = Chunks {
            next: AtomicUsize::new(0), count: len, len, size: 1, body: &body,
            panic: Mutex::default(),
        };
        let guard = LoanGuard {
            loan: Arc::new(Loan(RwLock::new(Some(&chunks as *const _ as usize)))),
            pool, lane: Lane::Window, _chunks: &chunks,
        };
        let helpers = pool.count.min(len) - 1;
        if helpers != 0 {
            let mut q = pool.queue.lock().unwrap();
            q.window_helpers.extend((0..helpers).map(|_| guard.loan.clone()));
            pool.ready.notify_all();
        }
        worker.work.as_ref().unwrap().send(guard.loan.clone()).expect("send worker stopped");
        worker.finished.recv().expect("send worker stopped");
        // A pool worker may have claimed the last partition. Revoking the
        // loan waits for all borrowers, including that worker.
        drop(guard);
        if let Some(panic) = chunks.panic.into_inner().unwrap() { resume_unwind(panic); }
    }
}
