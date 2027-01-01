use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

/// A future that is ready at some point in time.
///
/// Only the deadline is saved. The timer itself is started by the first poll, so a restored future
/// waits for whatever remains, or not at all if the deadline has passed in the meantime.
#[derive(Debug, Serialize, Deserialize)]
pub struct Sleep {
    deadline: SystemTime,
    #[serde(skip)]
    timer: Option<Arc<Mutex<Waker>>>,
}

pub fn sleep(duration: Duration) -> Sleep {
    sleep_until(SystemTime::now() + duration)
}

/// This uses the system time because it has to make sense to other processes.
pub fn sleep_until(deadline: SystemTime) -> Sleep {
    Sleep { deadline, timer: None }
}

impl Sleep {
    pub fn deadline(&self) -> SystemTime {
        self.deadline
    }
}

impl Future for Sleep {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let deadline = self.deadline;
        if deadline <= SystemTime::now() {
            return Poll::Ready(());
        }
        if let Some(timer) = &self.timer {
            timer.lock().unwrap().clone_from(cx.waker());
            // The timer may have used the previous waker just before.
            if deadline <= SystemTime::now() {
                return Poll::Ready(());
            }
            return Poll::Pending;
        }

        // A real runtime would have a timer wheel. A thread is enough here.
        let waker = Arc::new(Mutex::new(cx.waker().clone()));
        self.timer = Some(Arc::clone(&waker));
        thread::spawn(move || {
            while let Ok(remaining) = deadline.duration_since(SystemTime::now())
                && !remaining.is_zero()
            {
                thread::sleep(remaining);
            }
            waker.lock().unwrap().wake_by_ref();
        });
        Poll::Pending
    }
}
