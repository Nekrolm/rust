#![feature(durable_coroutines)]

use std::collections::BTreeMap;
use std::pin::{Pin, pin};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use durable::{Error, Sleep, block_on, poll_once, restore_like, save, sleep_until};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Report {
    counts: BTreeMap<String, u32>,
    last: Option<(u8, String)>,
}

/// A future that is ready when it is polled for the second time. Tests that count suspension points
/// cannot use a timer, as that may already have expired.
#[derive(Serialize, Deserialize)]
struct Yield(bool);

impl Future for Yield {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            return Poll::Ready(());
        }
        self.0 = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

#[durable]
async fn count(word: String) -> u32 {
    Yield(false).await;
    word.len() as u32
}

#[durable]
async fn report(words: Vec<String>) -> Report {
    let mut report = Report { counts: BTreeMap::new(), last: None };
    let mut words = words;
    while let Some(word) = words.pop() {
        let n = count(word.clone()).await;
        report.last = Some((n as u8, word.clone()));
        *report.counts.entry(word).or_default() += n;
    }
    report
}

fn words() -> Vec<String> {
    ["a", "bc", "a", "def"].map(str::to_owned).to_vec()
}

#[test]
fn every_suspension_point() {
    let expected = block_on(report(words()));
    assert_eq!(expected.counts["a"], 2);

    let mut future = Box::pin(report(words()));
    let mut snapshots = vec![save(future.as_mut()).unwrap()];
    let result = loop {
        match poll_once(&mut future) {
            Poll::Ready(result) => break result,
            Poll::Pending => snapshots.push(save(future.as_mut()).unwrap()),
        }
        // Continue with a restored future each time.
        future = unsafe { restore_like(report, snapshots.last().unwrap()).unwrap() };
    };
    assert_eq!(result, expected);
    assert_eq!(snapshots.len(), 1 + words().len());

    for snapshot in snapshots {
        assert_eq!(block_on(unsafe { restore_like(report, &snapshot).unwrap() }), expected);
    }
}

#[durable]
async fn wait(timer: Sleep) -> SystemTime {
    let deadline = timer.deadline();
    timer.await;
    deadline
}

#[test]
fn timer_keeps_its_deadline() {
    let deadline = SystemTime::now() + Duration::from_millis(200);
    let mut future = Box::pin(wait(sleep_until(deadline)));
    assert!(poll_once(&mut future).is_pending());
    let snapshot = save(future.as_mut()).unwrap();
    drop(future);

    // The restored timer has to be registered again, or this would hang.
    let future = unsafe { restore_like(wait, &snapshot).unwrap() };
    assert_eq!(block_on(future), deadline);
    assert!(SystemTime::now() >= deadline);

    // Nothing to wait for anymore.
    let mut future = unsafe { restore_like(wait, &snapshot).unwrap() };
    assert_eq!(poll_once(&mut future), Poll::Ready(deadline));
}

/// A snapshot from an earlier build. This must not change, unless the version of the format does.
#[test]
fn stored_snapshot() {
    let snapshot = include_bytes!("count.snapshot");
    let mut future = Box::pin(count("word".to_owned()));
    assert!(poll_once(&mut future).is_pending());
    assert_eq!(
        save(future.as_mut()).unwrap().escape_ascii().to_string(),
        snapshot.escape_ascii().to_string()
    );
    assert_eq!(block_on(unsafe { restore_like(count, snapshot).unwrap() }), 4);
}

#[test]
fn rejected_snapshots() {
    let snapshot = save(pin!(count("a".to_owned()))).unwrap();
    let restore = |snapshot: &[u8]| unsafe { restore_like(count, snapshot) }.err();

    assert!(restore(&snapshot).is_none());
    assert!(matches!(
        unsafe { restore_like(report, &snapshot) }.err(),
        Some(Error::FunctionMismatch { .. })
    ));
    for len in 0..snapshot.len() {
        assert!(matches!(restore(&snapshot[..len]), Some(Error::UnexpectedEnd)));
    }
    let mut long = snapshot.clone();
    long.push(0);
    assert!(matches!(restore(&long), Some(Error::TrailingBytes(1))));
}
