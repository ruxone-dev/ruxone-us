// SPDX-License-Identifier: GPL-2.0-or-later
//! A thread for work that can wait for a file, so that the bus goes on
//! answering meanwhile. Jobs run one by one, in the order they came.

use std::future::poll_fn;
use std::io;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};

type Job = Box<dyn FnOnce() + Send>;

/// Cheap to clone. The thread ends with the last clone.
#[derive(Clone)]
pub(crate) struct Worker(Sender<Job>);

/// Where a job leaves its result.
struct Answer<T> {
    result: Option<T>,
    /// The job ended, or never will run.
    over: bool,
    waker: Option<Waker>,
}

fn lock<T>(answer: &Mutex<Answer<T>>) -> MutexGuard<'_, Answer<T>> {
    answer.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Goes with the job, so that the caller also hears of one that panicked or
/// was dropped.
struct End<T>(Arc<Mutex<Answer<T>>>);

impl<T> Drop for End<T> {
    fn drop(&mut self) {
        let mut answer = lock(&self.0);
        answer.over = true;
        if let Some(waker) = answer.waker.take() {
            waker.wake();
        }
    }
}

impl Worker {
    pub fn start(name: &str) -> io::Result<Self> {
        let (sender, jobs) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                for job in jobs {
                    // A job that panics must not take later ones with it.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                }
            })?;
        Ok(Self(sender))
    }

    /// Do `job` in its turn; nobody waits for it.
    pub fn send(&self, job: impl FnOnce() + Send + 'static) {
        let _ = self.0.send(Box::new(job));
    }

    /// The result of `job`; `None` if it did not end.
    pub async fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let answer = Arc::new(Mutex::new(Answer {
            result: None,
            over: false,
            waker: None,
        }));
        let end = End(Arc::clone(&answer));
        let _ = self.0.send(Box::new(move || {
            let result = job();
            lock(&end.0).result = Some(result);
        }));
        poll_fn(|context| {
            let mut answer = lock(&answer);
            if answer.over {
                return Poll::Ready(answer.result.take());
            }
            answer.waker = Some(context.waker().clone());
            Poll::Pending
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_in_order_and_survives_a_panic() {
        let worker = Worker::start("test").unwrap_or_else(|e| panic!("{e}"));
        let log = Arc::new(Mutex::new(Vec::new()));
        let job = |n: u32| {
            let log = Arc::clone(&log);
            worker.run(move || {
                assert!(n != 1, "a job that panics");
                log.lock().map(|mut l| l.push(n)).is_ok()
            })
        };
        let results = [0, 1, 2].map(|n| zbus::block_on(job(n)));
        assert_eq!(results, [Some(true), None, Some(true)]);
        assert_eq!(log.lock().map(|l| l.clone()).ok(), Some(vec![0, 2]));
    }
}
