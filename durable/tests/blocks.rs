//! Durable async blocks and async closures.

#![feature(durable_coroutines, stmt_expr_attributes)]

use std::pin::{Pin, pin};
use std::task::{Context, Poll};

use durable::{
    Durable, Error, Owned, block_on, join_all, poll_once, restore_compatible_like, restore_like,
    save,
};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct Pause(bool);

fn pause() -> Pause {
    Pause(false)
}

impl Future for Pause {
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

fn snapshot<F: Future + Durable<Refs = Owned>>(future: F) -> Vec<u8> {
    let mut future = pin!(future);
    assert!(poll_once(&mut future).is_pending());
    save(future).unwrap()
}

#[test]
fn block() {
    let make = |text: String| {
        #[durable]
        async move {
            pause().await;
            text
        }
    };
    let snapshot = snapshot(make("a".to_owned()));
    let future = unsafe { restore_like(make, &snapshot).unwrap() };
    assert_eq!(block_on(future), "a");

    // The block itself can tell what its type is, without a function that returns it.
    let block = make("b".to_owned());
    let future = unsafe { restore_like(move || block, &snapshot).unwrap() };
    assert_eq!(block_on(future), "a");
}

#[test]
fn closure() {
    let text = "a".to_owned();
    let closure = #[durable]
    async move |x: u32| {
        pause().await;
        format!("{text}{x}")
    };
    let snapshot = snapshot(closure.clone()(1));
    let future = unsafe { restore_like(closure, &snapshot).unwrap() };
    assert_eq!(block_on(future), "a1");
}

#[test]
fn many_blocks() {
    let make = || {
        join_all((0..3u32).map(|i| {
            #[durable]
            async move {
                for _ in 0..i {
                    pause().await;
                }
                i
            }
        }))
    };
    let snapshot = snapshot(make());
    let future = unsafe { restore_like(make, &snapshot).unwrap() };
    assert_eq!(block_on(future), [0, 1, 2]);
}

// The name of a generic function must not contain the location of a block in the source.
#[durable]
async fn twice<F: Future<Output = u32> + Durable<Refs = Owned>>(future: F) -> u32 {
    future.await * 2
}

#[test]
fn block_as_generic_argument() {
    let make = || {
        twice(
            #[durable(name = "inner")]
            async {
                pause().await;
                2
            },
        )
    };
    let snapshot = snapshot(make());
    let text = String::from_utf8_lossy(&snapshot);
    assert!(text.contains("blocks::twice<inner>"), "{text}");
    assert!(!text.contains(".rs"), "{text}");
    assert_eq!(block_on(unsafe { restore_like(make, &snapshot).unwrap() }), 4);
}

mod v1 {
    use super::*;

    pub fn named(x: u32) -> impl Future<Output = u32> + Durable<Refs = Owned> {
        #[durable(name = "named")]
        async move {
            pause().await;
            x
        }
    }
}

mod v2 {
    use super::*;

    pub fn named(x: u32) -> impl Future<Output = u32> + Durable<Refs = Owned> {
        #[durable(name = "named")]
        async move {
            pause().await;
            x + 1
        }
    }
}

#[test]
fn changed_block() {
    let snapshot = snapshot(v1::named(1));
    let error = unsafe { restore_like(v2::named, &snapshot) }.err().unwrap();
    assert!(matches!(error, Error::SourceChanged { .. }));
    let future = unsafe { restore_compatible_like(v2::named, &snapshot).unwrap() };
    assert_eq!(block_on(future), 2);
}

// Which one of several blocks is meant is not clear anymore after a change.
#[durable(name = "numbered")]
async fn numbered_v1(x: u32) -> (Vec<u8>, u32) {
    let first = #[durable]
    async move {
        pause().await;
        x
    };
    let second = #[durable]
    async move {
        x
    };
    (snapshot(first), second.await)
}

#[durable(name = "numbered")]
async fn numbered_v2(x: u32, snapshot: Vec<u8>) -> Option<Error> {
    let first = #[durable]
    async move {
        pause().await;
        x + 1
    };
    let _second = #[durable]
    async move {
        x
    };
    unsafe { restore_compatible_like(move || first, &snapshot) }.err()
}

#[test]
fn changed_block_without_name() {
    let (snapshot, _) = block_on(numbered_v1(1));
    let error = block_on(numbered_v2(1, snapshot)).unwrap();
    assert!(
        matches!(&error, Error::AmbiguousName { name, .. } if name == "numbered::{async block}#1"),
        "{error}",
    );
}
