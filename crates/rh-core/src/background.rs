//! Work that may take its time, kept off the sampler's thread: programs with
//! a deadline, and jobs whose last answer a sample reads while the next one
//! is worked out.

use std::io::Read;
use std::process::{Command, Output, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// Most of a program's output that is kept.
const OUTPUT_CAP: u64 = 16 << 20;

/// Runs a program to its end, or kills it at `deadline`. Never waits longer:
/// one that cannot be killed (stuck in the kernel, or running as root through
/// sudo) is left for a thread of its own to reap.
pub fn output_within(cmd: &mut Command, deadline: Duration) -> std::io::Result<Output> {
    let mut child = cmd
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    fn collect(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = mpsc::channel();
        if let Some(p) = pipe {
            std::thread::spawn(move || {
                let mut b = Vec::new();
                let _ = p.take(OUTPUT_CAP).read_to_end(&mut b);
                let _ = tx.send(b);
            });
        }
        rx
    }
    let (out, err) = (collect(child.stdout.take()), collect(child.stderr.take()));
    let start = Instant::now();
    let mut nap = Duration::from_millis(2);
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if start.elapsed() >= deadline {
            let _ = child.kill();
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("no answer within {} s", deadline.as_secs()),
            ));
        }
        std::thread::sleep(nap);
        nap = (nap * 2).min(Duration::from_millis(50));
    };
    // The pipes close with the program, unless it left a child holding them.
    let rest = Duration::from_secs(1);
    Ok(Output {
        status,
        stdout: out.recv_timeout(rest).unwrap_or_default(),
        stderr: err.recv_timeout(rest).unwrap_or_default(),
    })
}

struct State<T> {
    value: T,
    done: Option<Instant>,
    took: Duration,
    busy: bool,
}

/// The last answer to a slow question, asked again on a thread of its own
/// once it is old. A question that never returns is never asked twice at
/// once.
pub struct Job<T> {
    state: Arc<Mutex<State<T>>>,
}

impl<T: Default> Default for Job<T> {
    fn default() -> Self {
        Job {
            state: Arc::new(Mutex::new(State {
                value: T::default(),
                done: None,
                took: Duration::ZERO,
                busy: false,
            })),
        }
    }
}

impl<T: Clone + Send + 'static> Job<T> {
    /// What is known now. Asks again when the answer is older than `every`,
    /// and older than 50 times what it took to work out, so a slow question
    /// is a rare one. `ask` returns `None` to keep the last answer.
    pub fn poll(&self, every: Duration, ask: impl FnOnce() -> Option<T> + Send + 'static) -> T {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let due = s
            .done
            .is_none_or(|t| t.elapsed() >= every.max(s.took.saturating_mul(50)));
        if due && !s.busy {
            s.busy = true;
            let state = self.state.clone();
            let spawned = std::thread::Builder::new().spawn(move || {
                /// Lets the next question through even if this one panics.
                struct Done<T>(Arc<Mutex<State<T>>>, Instant);
                impl<T> Drop for Done<T> {
                    fn drop(&mut self) {
                        let mut s = self.0.lock().unwrap_or_else(|e| e.into_inner());
                        s.took = self.1.elapsed();
                        s.done = Some(Instant::now());
                        s.busy = false;
                    }
                }
                let done = Done(state, Instant::now());
                if let Some(v) = ask() {
                    done.0.lock().unwrap_or_else(|e| e.into_inner()).value = v;
                }
            });
            if spawned.is_err() {
                s.busy = false;
            }
        }
        s.value.clone()
    }

    /// The last answer, without asking.
    pub fn last(&self) -> T {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .value
            .clone()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_program_that_hangs_is_cut_off() {
        let ok = output_within(
            Command::new("sh").args(["-c", "echo out; echo err >&2; exit 3"]),
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(ok.status.code(), Some(3));
        assert_eq!(
            (&ok.stdout[..], &ok.stderr[..]),
            (&b"out\n"[..], &b"err\n"[..])
        );
        let start = Instant::now();
        let e = output_within(Command::new("sleep").arg("30"), Duration::from_millis(100));
        assert_eq!(e.unwrap_err().kind(), std::io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_job_that_panics_or_fails_keeps_its_answer_and_is_asked_again() {
        let job: Job<u32> = Job::default();
        let settle = |want: u32, ask: fn() -> Option<u32>| {
            let start = Instant::now();
            job.poll(Duration::ZERO, ask);
            loop {
                let s = job.state.lock().unwrap_or_else(|e| e.into_inner());
                if !s.busy {
                    assert_eq!(s.value, want);
                    break;
                }
                drop(s);
                assert!(start.elapsed() < Duration::from_secs(10));
                std::thread::sleep(Duration::from_millis(2));
            }
            job.state.lock().unwrap().took = Duration::ZERO;
        };
        settle(1, || Some(1));
        settle(1, || None);
        settle(1, || panic!("expected in this test"));
        settle(2, || Some(2));
    }
}
