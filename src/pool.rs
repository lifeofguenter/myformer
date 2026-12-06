//! Runs jobs on a fixed number of threads, each with state of its own (a
//! server connection). The first error stops the others taking new jobs and
//! sets `stop`, which long jobs check between rows.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use anyhow::Result;

pub fn run<J, S, R>(
    jobs: Vec<J>,
    threads: usize,
    stop: &AtomicBool,
    init: impl Fn() -> Result<S> + Sync,
    work: impl Fn(&mut S, J) -> Result<R> + Sync,
) -> Result<Vec<R>>
where
    J: Send,
    R: Send,
{
    let threads = threads.clamp(1, jobs.len().max(1));
    let queue = Mutex::new(jobs.into_iter());
    let results = Mutex::new(Vec::new());
    let first_error = Mutex::new(None);
    thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                let mut state = None;
                loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let Some(job) = queue.lock().expect("queue").next() else {
                        break;
                    };
                    let result = (|| {
                        if state.is_none() {
                            state = Some(init()?);
                        }
                        work(state.as_mut().expect("state"), job)
                    })();
                    match result {
                        Ok(r) => results.lock().expect("results").push(r),
                        Err(e) => {
                            // Only the first: the others are mostly its echo.
                            let mut first = first_error.lock().expect("error");
                            if first.is_none() && !stop.swap(true, Ordering::Relaxed) {
                                *first = Some(e);
                            }
                            break;
                        }
                    }
                }
            });
        }
    });
    if let Some(e) = first_error.into_inner().expect("error") {
        return Err(e);
    }
    if stop.load(Ordering::Relaxed) {
        anyhow::bail!("stopped");
    }
    Ok(results.into_inner().expect("results"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn runs_every_job_with_one_state_per_thread() {
        let inits = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let mut out = run(
            (0..100).collect(),
            4,
            &stop,
            || {
                inits.fetch_add(1, Ordering::Relaxed);
                Ok(0usize)
            },
            |seen, n: u32| {
                *seen += 1;
                Ok(n * 2)
            },
        )
        .unwrap();
        out.sort();
        assert_eq!(out, (0..100).map(|n| n * 2).collect::<Vec<_>>());
        assert!(inits.load(Ordering::Relaxed) <= 4);
    }

    #[test]
    fn the_first_error_stops_the_rest() {
        let stop = AtomicBool::new(false);
        let done = AtomicUsize::new(0);
        let err = run(
            (0..1000).collect(),
            1,
            &stop,
            || Ok(()),
            |_, n: u32| {
                if n == 3 {
                    anyhow::bail!("job {n} failed");
                }
                done.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "job 3 failed");
        assert_eq!(done.load(Ordering::Relaxed), 3);
        assert!(stop.load(Ordering::Relaxed));
    }

    #[test]
    fn a_failing_init_is_the_error() {
        let stop = AtomicBool::new(false);
        let err = run(
            vec![1],
            3,
            &stop,
            || -> Result<()> { anyhow::bail!("no server") },
            |_, _: i32| Ok(()),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "no server");
    }

    #[test]
    fn no_jobs() {
        let stop = AtomicBool::new(false);
        let out: Vec<()> = run(Vec::<u8>::new(), 8, &stop, || Ok(()), |_, _| Ok(())).unwrap();
        assert!(out.is_empty());
    }
}
