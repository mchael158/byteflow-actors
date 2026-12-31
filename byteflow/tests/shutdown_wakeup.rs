//! Shutdown always returns, whatever the background threads are doing when
//! it is called.
//!
//! Regression: the stop flag was raised and announced without the lock the
//! waiting thread sleeps under. Between that thread's last look at the flag
//! and its wait, the announcement was lost: the supervisor thread then slept
//! forever, and the timer thread until its next deadline.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use byteflow::{Program, Runtime, RuntimeConfig, Supervisor};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

/// Runs `work` on another thread and fails if it hangs.
fn finishes(work: impl FnOnce() -> TestResult + Send + 'static) -> TestResult {
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(work());
    });
    match finished.recv_timeout(Duration::from_secs(60)) {
        Ok(result) => result,
        Err(_) => Err("shutdown never returned".into()),
    }
}

/// Sweeps the moment of the shutdown over the start of the other thread.
fn spin(cycle: u64) {
    let until = Instant::now() + Duration::from_nanos((cycle * 997) % 150_000);
    while Instant::now() < until {
        std::hint::spin_loop();
    }
}

fn sleeper() -> Program {
    let mut p = Program::new("sleeper");
    p.function("main", 0, |f| {
        let hour = f.load_i32(3_600_000);
        f.sleep(hour);
        f.return_(hour);
    });
    p
}

#[test]
fn stopping_a_supervisor_never_hangs() -> TestResult {
    finishes(|| {
        let rt = Runtime::new(sleeper().build()).map_err(|e| e.to_string())?;
        for cycle in 0..3_000 {
            let sup = Supervisor::new(rt.spawner()).map_err(|e| e.to_string())?;
            spin(cycle);
            sup.shutdown();
        }
        rt.shutdown();
        Ok(())
    })
}

#[test]
fn stopping_a_runtime_does_not_wait_for_sleeping_flows() -> TestResult {
    finishes(|| {
        for cycle in 0..3_000 {
            let config = RuntimeConfig {
                workers: 1,
                ..Default::default()
            };
            let rt = Runtime::with_config(sleeper().build(), config).map_err(|e| e.to_string())?;
            let _sleeping = rt.spawn(0, &[]).map_err(|e| e.to_string())?;
            spin(cycle);
            rt.shutdown();
        }
        Ok(())
    })
}
