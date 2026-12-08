//! Work shared out among a few threads: the reading and decoding of files on
//! the way into an arena, which a player waits through.

use std::sync::atomic::{AtomicUsize, Ordering};

/// The most threads a job is shared among, the caller's own included. The
/// jobs here are tens of milliseconds long; more threads than this cost more
/// to start than they save.
const MOST: usize = 4;

/// `work(0)`, `work(1)` and so on to `work(count - 1)`, done on up to
/// [`MOST`] threads at once and handed back in that order.
///
/// What comes back is what a plain loop gives, provided `work` gives the same
/// answer for the same number whichever thread asks and whenever: reading a
/// file and decoding it does. Nothing here may log, or read the game's clock
/// (which a thread holds for itself: see `clock`); the caller does that, in
/// order, with what comes back.
///
/// A machine with one processor, or one that will start no more threads, does
/// the work in the plain loop. A panic in `work` is the caller's panic, as it
/// would have been.
pub fn each<T: Send>(count: usize, work: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(MOST);
    each_on(threads, count, work)
}

/// [`each`] on a given number of threads.
fn each_on<T: Send>(threads: usize, count: usize, work: impl Fn(usize) -> T + Sync) -> Vec<T> {
    if threads.min(count) < 2 {
        return (0..count).map(work).collect();
    }
    let next = AtomicUsize::new(0);
    // Takes the next number nobody has, until there are none.
    let take = || {
        let mut done = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i >= count {
                break done;
            }
            done.push((i, work(i)));
        }
    };
    let mut all = std::thread::scope(|scope| {
        let others: Vec<_> = (1..threads.min(count))
            .filter_map(|_| std::thread::Builder::new().spawn_scoped(scope, take).ok())
            .collect();
        let mut all = take();
        for other in others {
            match other.join() {
                Ok(done) => all.extend(done),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        all
    });
    all.sort_unstable_by_key(|(i, _)| *i);
    all.into_iter().map(|(_, done)| done).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_work_comes_back_whole_and_in_order() {
        for threads in [0, 1, 2, 3, 4, 9] {
            for count in [0, 1, 2, 3, 50, 257] {
                let asked = AtomicUsize::new(0);
                let got = each_on(threads, count, |i| {
                    asked.fetch_add(1, Ordering::Relaxed);
                    i * i
                });
                let plain: Vec<usize> = (0..count).map(|i| i * i).collect();
                assert_eq!(got, plain, "{threads} threads, {count} pieces");
                assert_eq!(
                    asked.load(Ordering::Relaxed),
                    count,
                    "each piece done once: {threads} threads, {count} pieces"
                );
            }
        }
        assert_eq!(each(3, |i| i + 1), [1, 2, 3]);
    }

    #[test]
    #[should_panic(expected = "the third piece")]
    fn a_panic_in_shared_work_is_the_callers() {
        each_on(4, 8, |i| assert!(i != 2, "the third piece"));
    }
}
