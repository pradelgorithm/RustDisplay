//! One bounded encoder pool with explicit worker termination ownership.
//! Borrowed capture work completes synchronously; no global pool is used.
use super::Error;
use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    thread::JoinHandle,
};

pub(super) struct EncodingWorkers {
    // The pool must be dropped before joining: its drop wakes idle workers to exit.
    pool: Option<rayon::ThreadPool>,
    threads: Vec<JoinHandle<()>>,
}

impl EncodingWorkers {
    pub(super) fn new(count: usize) -> Result<Self, Error> {
        Self::build(count, |thread| {
            std::thread::Builder::new()
                .name(format!("dockcap.encode.{}", thread.index()))
                .stack_size(2 * 1024 * 1024)
                .spawn(move || {
                    crate::frame_scheduling::prioritize_encoder_thread();
                    thread.run();
                })
        })
    }

    fn build(
        count: usize,
        mut spawn: impl FnMut(rayon::ThreadBuilder) -> std::io::Result<JoinHandle<()>>,
    ) -> Result<Self, Error> {
        let count = count.clamp(1, 8);
        let mut owner = Self {
            pool: None,
            threads: Vec::with_capacity(count),
        };
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(count)
            .spawn_handler(|thread| {
                owner.threads.push(spawn(thread)?);
                Ok(())
            })
            .build()?;
        owner.pool = Some(pool);
        Ok(owner)
    }

    pub(super) fn len(&self) -> usize {
        self.threads.len()
    }

    pub(super) fn run<T: Send>(
        &self,
        work: impl FnOnce() -> Result<T, Error> + Send,
    ) -> Result<T, Error> {
        // Rayon joins scoped parallel work before install returns or unwinds.
        // A partial computational cache remains valid, while the damage owner
        // invalidates presentation state on this error as before.
        catch_unwind(AssertUnwindSafe(|| {
            self.pool.as_ref().unwrap().install(work)
        }))
        .unwrap_or(Err(Error::WorkerPanicked))
    }
}

impl Drop for EncodingWorkers {
    fn drop(&mut self) {
        drop(self.pool.take());
        // Also runs on partial build failure. Joining every admitted thread
        // avoids leaving detached workers after encoder shutdown/reconfiguration.
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    };

    #[test]
    fn errors_and_panics_finish_all_borrowed_work_before_return() {
        let workers = EncodingWorkers::new(2).unwrap();
        for panic in [false, true] {
            let completed = AtomicBool::new(false);
            let result: Result<(), Error> = workers.run(|| {
                let (first, ()) = rayon::join(
                    || {
                        if panic {
                            panic!("worker panic fixture");
                        }
                        Err(Error::Surface)
                    },
                    || {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        completed.store(true, Ordering::Release);
                    },
                );
                first
            });
            assert!(completed.load(Ordering::Acquire));
            assert!(if panic {
                matches!(result, Err(Error::WorkerPanicked))
            } else {
                matches!(result, Err(Error::Surface))
            });
            // A caught task panic must not poison subsequent pool admission.
            assert_eq!(workers.run(|| Ok(42)).unwrap(), 42);
        }
    }

    #[test]
    fn workers_are_reused_and_joined_at_owner_drop() {
        let exited = Arc::new(AtomicUsize::new(0));
        let workers = EncodingWorkers::build(3, |thread| {
            let exited = Arc::clone(&exited);
            std::thread::Builder::new().spawn(move || {
                thread.run();
                exited.fetch_add(1, Ordering::Release);
            })
        })
        .unwrap();
        let ids = || {
            workers
                .pool
                .as_ref()
                .unwrap()
                .broadcast(|_| std::thread::current().id())
        };
        assert_eq!(workers.len(), 3);
        assert_eq!(ids(), ids());
        assert_eq!(exited.load(Ordering::Acquire), 0);
        drop(workers);
        assert_eq!(exited.load(Ordering::Acquire), 3);
    }

    #[test]
    fn partial_build_failure_joins_every_admitted_worker() {
        let exited = Arc::new(AtomicBool::new(false));
        let result = EncodingWorkers::build(2, |thread| {
            if thread.index() == 1 {
                return Err(std::io::Error::other("worker admission fixture"));
            }
            let exited = Arc::clone(&exited);
            std::thread::Builder::new().spawn(move || {
                thread.run();
                exited.store(true, Ordering::Release);
            })
        });
        assert!(matches!(result, Err(Error::WorkerStart(_))));
        assert!(exited.load(Ordering::Acquire));
    }
}
