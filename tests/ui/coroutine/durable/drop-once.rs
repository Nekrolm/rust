// Everything that a restored future owns is dropped exactly once, no matter if it is completed, if
// it is dropped while it is suspended, or if restoring it fails or panics in the middle.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ run-pass
//@ needs-unwind
//@ compile-flags: -Zvalidate-mir

#![feature(durable_coroutines)]

extern crate durable_rt;

use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};

use durable_rt::*;

thread_local! {
    static ALIVE: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
    static PANIC_ON_RESTORE: Cell<Option<u32>> = const { Cell::new(None) };
}

/// Keeps track of all its instances.
struct Tracked(u32);

impl Tracked {
    fn new(id: u32) -> Self {
        ALIVE.with_borrow_mut(|alive| alive.push(id));
        Tracked(id)
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        ALIVE.with_borrow_mut(|alive| {
            let index = alive.iter().position(|&id| id == self.0).expect("dropped twice");
            alive.swap_remove(index);
        })
    }
}

unsafe impl Durable for Tracked {
    type Refs = Owned;

    unsafe fn save(this: *const Self, out: &mut dyn Sink) -> Result<(), Error> {
        unsafe { Durable::save(&raw const (*this).0, out) }
    }

    unsafe fn attach(_: *mut Self) -> Result<(), Error> {
        Ok(())
    }

    unsafe fn restore(slot: *mut Self, src: &mut dyn Source) -> Result<(), Error> {
        let Some(Token::Int(id)) = src.take() else { return Err(Error::Custom("no id")) };
        if PANIC_ON_RESTORE.get() == Some(id as u32) {
            panic!("cannot restore {id}");
        }
        Ok(unsafe { slot.write(Tracked::new(id as u32)) })
    }
}

fn alive() -> Vec<u32> {
    let mut alive = ALIVE.with_borrow(|alive| alive.clone());
    alive.sort();
    alive
}

#[durable]
async fn inner(a: Tracked) -> Tracked {
    let b = Tracked::new(2);
    yield_now().await;
    drop(b);
    a
}

#[durable]
async fn outer(a: Tracked, b: Tracked, consume: bool) {
    let c = Tracked::new(3);
    if consume {
        drop(b);
    }
    let _a = inner(a).await;
    let _d = Tracked::new(4);
    yield_now().await;
    drop(c);
}

fn make(consume: bool) -> impl Future<Output = ()> + Durable<Refs = Owned> {
    outer(Tracked::new(0), Tracked::new(1), consume)
}

fn test(consume: bool, polls: usize, expected: &[u32]) {
    let mut future = Box::pin(make(consume));
    for _ in 0..polls {
        assert!(poll(&mut future).is_pending());
    }
    assert_eq!(alive(), expected);
    let tokens = save(&mut future).unwrap();
    assert_eq!(alive(), expected);
    drop(future);
    assert_eq!(alive(), []);

    let like = || make(consume);

    // Dropped right away.
    let future = restore(like(), tokens.clone()).unwrap();
    assert_eq!(alive(), expected);
    drop(future);
    assert_eq!(alive(), []);

    // Completed.
    let future = restore(like(), tokens.clone()).unwrap();
    finish(future);
    assert_eq!(alive(), []);

    // Cut off anywhere.
    for len in 0..tokens.len() {
        assert!(restore(like(), tokens[..len].to_vec()).is_err());
        assert_eq!(alive(), []);
    }

    // Panicking anywhere.
    for &id in expected {
        PANIC_ON_RESTORE.set(Some(id));
        assert!(catch_unwind(AssertUnwindSafe(|| restore(like(), tokens.clone()))).is_err());
        PANIC_ON_RESTORE.set(None);
        assert_eq!(alive(), []);
    }
}

/// What is left of `option` has to be dropped only on some paths to the end of the function.
#[durable]
async fn contents_moved(option: Option<Tracked>, pair: (Tracked, Tracked)) {
    let _a = Tracked::new(3);
    let (_b, _c) = pair;
    if let Some(_moved) = option {
        yield_now().await;
    }
    yield_now().await;
}

fn test_contents_moved() {
    let make = || contents_moved(Some(Tracked::new(0)), (Tracked::new(1), Tracked::new(2)));
    for (polls, expected) in [(0, &[0, 1, 2][..]), (1, &[0, 1, 2, 3]), (2, &[1, 2, 3])] {
        for finish_it in [false, true] {
            let mut future = Box::pin(make());
            for _ in 0..polls {
                assert!(poll(&mut future).is_pending());
            }
            let tokens = save(&mut future).unwrap();
            drop(future);
            assert_eq!(alive(), []);
            let future = restore(make(), tokens).unwrap();
            assert_eq!(alive(), expected);
            if finish_it {
                finish(future);
            } else {
                drop(future);
            }
            assert_eq!(alive(), []);
        }
    }
}

/// Whether the contents have been moved depends on the arguments. What has not been moved yet has
/// to be dropped if this panics in the middle of it.
#[durable]
async fn contents_maybe_moved(
    option: Option<Tracked>,
    pair: (Tracked, Tracked),
    take: bool,
    panics: bool,
) {
    yield_now().await;
    if take {
        if let Some(_moved) = option {
            yield_now().await;
        }
        let _b = pair.0;
        if panics {
            panic!("half of it is moved");
        }
        let _c = pair.1;
    }
    yield_now().await;
}

fn test_contents_maybe_moved() {
    for (take, panics, polls, expected) in [
        (false, false, 1, &[0, 1, 2][..]),
        (false, false, 2, &[0, 1, 2]),
        (true, false, 1, &[0, 1, 2]),
        (true, false, 2, &[0, 1, 2]),
        (true, false, 3, &[]),
        (true, true, 1, &[0, 1, 2]),
        (true, true, 2, &[0, 1, 2]),
    ] {
        let make = || {
            let pair = (Tracked::new(1), Tracked::new(2));
            contents_maybe_moved(Some(Tracked::new(0)), pair, take, panics)
        };
        for finish_it in [false, true] {
            let mut future = Box::pin(make());
            for _ in 0..polls {
                assert!(poll(&mut future).is_pending());
            }
            let tokens = save(&mut future).unwrap();
            drop(future);
            assert_eq!(alive(), []);
            let future = restore(make(), tokens).unwrap();
            assert_eq!(alive(), expected);
            if finish_it {
                let result = catch_unwind(AssertUnwindSafe(|| finish(future)));
                assert_eq!(result.is_err(), panics);
            } else {
                drop(future);
            }
            assert_eq!(alive(), []);
        }
    }
}

fn main() {
    test_contents_maybe_moved();
    test_contents_moved();
    test(false, 0, &[0, 1]);
    test(false, 1, &[0, 1, 2, 3]);
    test(false, 2, &[0, 1, 3, 4]);
    test(true, 1, &[0, 2, 3]);
    test(true, 2, &[0, 3, 4]);
}
