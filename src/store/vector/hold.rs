use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::testing::BLOCKED;

struct Hold {
    key: String,
    reached: AtomicBool,
    released: AtomicBool,
}

static HOLDS: Mutex<Vec<Arc<Hold>>> = Mutex::new(Vec::new());

pub(crate) fn at(key: &str) {
    let found = super::lock(&HOLDS)
        .iter()
        .find(|hold| hold.key == key && !hold.reached.swap(true, Ordering::SeqCst))
        .cloned();
    let Some(hold) = found else {
        return;
    };
    let deadline = Instant::now() + BLOCKED;
    while !hold.released.load(Ordering::SeqCst) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(1));
    }
}

/// True while a test holds `key`, for a caller that skips its work instead of waiting
pub(crate) fn paused(key: &str) -> bool {
    super::lock(&HOLDS).iter().any(|hold| {
        let held = hold.key == key && !hold.released.load(Ordering::SeqCst);
        if held {
            hold.reached.store(true, Ordering::SeqCst);
        }
        held
    })
}

/// Releases its hold when dropped, so a failing test never leaves a thread waiting
pub(crate) struct Guard(Arc<Hold>);

pub(crate) fn set(key: impl Into<String>) -> Guard {
    let hold = Arc::new(Hold {
        key: key.into(),
        reached: AtomicBool::new(false),
        released: AtomicBool::new(false),
    });
    super::lock(&HOLDS).push(Arc::clone(&hold));
    Guard(hold)
}

impl Guard {
    pub(crate) fn wait_reached(&self) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !self.0.reached.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "nothing reached {}", self.0.key);
            thread::sleep(Duration::from_millis(1));
        }
    }

    pub(crate) fn release(&self) {
        self.0.released.store(true, Ordering::SeqCst);
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.release();
        super::lock(&HOLDS).retain(|hold| !Arc::ptr_eq(hold, &self.0));
    }
}
