//! VM-thread continuations for detached jobs. The task queue keeps their frames rooted.
use super::jobs::JobHandle;
use crate::runtime::{CodeRef, Cont, Frame, ResumeAction, TaskState, Val, Vm};

fn mark(h: JobHandle) -> Val {
    Val {
        tag: 0xfc,
        data: h.0,
    }
}

pub(crate) fn park(vm: &Vm, words: &[u32], pc: usize, stack: &[Val], f: &Frame, h: JobHandle) {
    let mut saved = stack.to_vec();
    saved.push(mark(h));
    vm.engine.jobs.mark_wait(h);
    vm.pending.borrow_mut().push(TaskState {
        frames: vec![Cont {
            code: CodeRef::capture(vm, f.proc_index, words),
            pc,
            stack: saved,
            f: f.parked(),
            proc: vm.exec.current_proc(),
            action: ResumeAction::None,
            hook: None,
            stat_cycle: None,
        }],
        wake: u64::MAX,
        winget: None,
        prompt: None,
    });
}

pub(crate) fn resume(vm: &Vm, h: JobHandle, value: Val) {
    let mark = mark(h);
    // The pump calls once per parked waiter, in registration order within a job.
    let mut tasks = vm.pending.borrow_mut();
    let pos = tasks.iter().position(|task| {
        task.wake == u64::MAX
            && task.frames.first().and_then(|frame| frame.stack.last()) == Some(&mark)
    });
    let Some(pos) = pos else { return };
    let mut frames = tasks.remove(pos).frames;
    drop(tasks);
    *frames[0].stack.last_mut().unwrap() = value;
    vm.resume_chain(frames);
}
