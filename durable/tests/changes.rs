//! Restoring a snapshot after the function or a type has been changed.

#![feature(durable_coroutines)]

use std::pin::pin;
use std::task::Poll;

use durable::{
    Durable, Error, Owned, block_on, poll_once, restore_compatible_like, restore_like, save,
};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct Yield(bool);

pub fn pause() -> Yield {
    Yield(false)
}

pub fn other_pause() -> Yield {
    Yield(false)
}

impl Future for Yield {
    type Output = ();

    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<()> {
        if self.0 {
            return Poll::Ready(());
        }
        self.0 = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

mod v1 {
    use super::*;

    #[derive(Serialize, Deserialize)]
    pub struct Item {
        pub name: String,
        pub removed: u32,
    }

    impl Item {
        fn new(name: String) -> Item {
            Item { name, removed: 1 }
        }
    }

    #[durable(name = "task")]
    pub async fn task(name: String, count: u32) -> String {
        let item = Item::new(name);
        pause().await;
        format!("{} {count}", item.name)
    }

    #[durable(name = "outer")]
    pub async fn outer(name: String) -> String {
        task(name, 3).await
    }

    #[durable(name = "conditional")]
    pub async fn conditional(text: String, consume: bool) -> u32 {
        if consume {
            drop(text);
        }
        pause().await;
        1
    }

    #[durable(name = "ambiguous")]
    pub async fn ambiguous() -> u32 {
        pause().await;
        pause().await;
        1
    }
}

/// Only the type has been changed.
mod new_type {
    use super::*;

    #[derive(Serialize, Deserialize)]
    pub struct Item {
        #[serde(default)]
        pub added: Option<u64>,
        pub name: String,
        #[serde(default)]
        pub removed: u32,
    }

    #[durable(name = "task")]
    pub async fn task(name: String, count: u32) -> String {
        let item = Item::new(name);
        pause().await;
        format!("{} {count}", item.name)
    }

    impl Item {
        fn new(name: String) -> Item {
            Item { added: None, name, removed: 1 }
        }
    }
}

/// More suspension points and other code, but the same variables.
mod v2 {
    use v1::Item;

    use super::*;

    #[durable(name = "task")]
    pub async fn task(name: String, count: u32) -> String {
        let prefix = String::from("new");
        other_pause().await;
        drop(prefix);
        let item = Item { name, removed: 2 };
        pause().await;
        let count = count * 100;
        other_pause().await;
        format!("{} {count}", item.name)
    }

    #[durable(name = "ambiguous")]
    pub async fn ambiguous() -> u32 {
        other_pause().await;
        pause().await;
        pause().await;
        2
    }
}

/// Needs a variable that did not exist.
mod new_variable {
    use v1::Item;

    use super::*;

    #[durable(name = "task")]
    pub async fn task(name: String, count: u32) -> String {
        let item = Item { name, removed: 2 };
        let suffix = String::from("!");
        pause().await;
        format!("{} {count}{suffix}", item.name)
    }
}

/// A variable that may have been moved has another name.
mod renamed {
    use super::*;

    #[durable(name = "conditional")]
    pub async fn conditional(renamed: String, consume: bool) -> u32 {
        if consume {
            drop(renamed);
        }
        pause().await;
        2
    }
}

mod removed_state {
    use super::*;

    #[durable(name = "task")]
    pub async fn task(name: String, count: u32) -> String {
        other_pause().await;
        format!("{name} {count}")
    }
}

fn snapshot(future: impl Future + Durable<Refs = Owned>) -> Vec<u8> {
    let mut future = pin!(future);
    assert!(poll_once(&mut future).is_pending());
    save(future).unwrap()
}

#[test]
fn unchanged_source() {
    let snapshot = snapshot(v1::task("a".to_owned(), 3));
    let result = block_on(unsafe { restore_compatible_like(v1::task, &snapshot).unwrap() });
    assert_eq!(result, "a 3");
}

#[test]
fn changed_source() {
    let snapshot = snapshot(v1::task("a".to_owned(), 3));
    let error = unsafe { restore_like(v2::task, &snapshot) }.err();
    assert!(matches!(error, Some(Error::SourceChanged { function }) if function == "task"));
    let future = unsafe { restore_compatible_like(v2::task, &snapshot) };
    // `count` is not unique anymore.
    assert!(
        matches!(future.err(), Some(Error::AmbiguousName { name, .. }) if name.starts_with("count#"))
    );
}

mod v3 {
    use v1::Item;

    use super::*;

    #[durable(name = "task")]
    pub async fn task(name: String, count: u32) -> String {
        let prefix = String::from("new");
        other_pause().await;
        drop(prefix);
        let item = Item { name, removed: 2 };
        pause().await;
        let larger_count = count * 100;
        item.name + &larger_count.to_string()
    }

    #[durable(name = "outer")]
    pub async fn outer(name: String) -> String {
        let result = task(name, 4).await;
        format!("[{result}]")
    }
}

#[test]
fn compatible_change() {
    let suspended = snapshot(v1::task("a".to_owned(), 3));
    let start = save(pin!(v1::task("a".to_owned(), 3))).unwrap();
    for snapshot in [suspended, start] {
        assert!(unsafe { restore_like(v3::task, &snapshot) }.is_err());
        let result = block_on(unsafe { restore_compatible_like(v3::task, &snapshot).unwrap() });
        assert_eq!(result, "a300");
    }

    let nested = snapshot(v1::outer("a".to_owned()));
    assert!(unsafe { restore_like(v3::outer, &nested) }.is_err());
    let result = block_on(unsafe { restore_compatible_like(v3::outer, &nested).unwrap() });
    assert_eq!(result, "[a300]");
}

#[test]
fn incompatible_change() {
    let suspended = snapshot(v1::task("a".to_owned(), 3));
    let error = unsafe { restore_compatible_like(new_variable::task, &suspended) }.err();
    assert!(matches!(error, Some(Error::MissingValue { name, .. }) if name == "suffix"));
    let error = unsafe { restore_compatible_like(removed_state::task, &suspended) }.err();
    assert!(matches!(error, Some(Error::UnknownState { state, .. }) if state == "pause"));

    // This must not be mistaken for a variable that has been moved.
    for consume in [false, true] {
        let suspended = snapshot(v1::conditional("a".to_owned(), consume));
        let error = unsafe { restore_compatible_like(renamed::conditional, &suspended) }.err();
        assert!(matches!(error, Some(Error::MissingValue { name, .. }) if name == "renamed"));
        let future = unsafe { restore_like(v1::conditional, &suspended) };
        assert_eq!(block_on(future.unwrap()), 1);
    }

    // The first `pause()` could be any of the new ones.
    let suspended = snapshot(v1::ambiguous());
    assert!(unsafe { restore_compatible_like(v1::ambiguous, &suspended) }.is_ok());
    let error = unsafe { restore_compatible_like(v2::ambiguous, &suspended) }.err();
    assert!(matches!(error, Some(Error::AmbiguousName { name, .. }) if name == "pause#1"));
}

#[test]
fn changed_type() {
    let snapshot = snapshot(v1::task("a".to_owned(), 3));
    let result = block_on(unsafe { restore_like(new_type::task, &snapshot).unwrap() });
    assert_eq!(result, "a 3");
}
