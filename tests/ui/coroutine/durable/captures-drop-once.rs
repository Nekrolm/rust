// What a durable async block or closure captures is dropped exactly once, and in the same order as
// by an ordinary one, also if something panics.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ run-pass
//@ needs-unwind
//@ compile-flags: -Zvalidate-mir

#![feature(durable_coroutines, stmt_expr_attributes)]

extern crate durable_rt;

use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::{Pin, pin};
use std::task::{Context, Waker};

use durable_rt::*;

thread_local! {
    static DROPPED: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
    static PANIC_IN_DROP: Cell<u32> = const { Cell::new(0) };
}

struct Tracked(u32);

impl Drop for Tracked {
    fn drop(&mut self) {
        DROPPED.with_borrow_mut(|dropped| dropped.push(self.0));
        if PANIC_IN_DROP.get() == self.0 {
            PANIC_IN_DROP.set(0);
            panic!("drop of {}", self.0);
        }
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
        unsafe { Durable::restore(&raw mut (*slot).0, src) }
    }
}

/// Polls the future up to `polls` times, drops it, and returns what has been dropped.
fn run(future: impl Future, polls: u32, panic_in_drop: u32) -> Vec<u32> {
    PANIC_IN_DROP.set(panic_in_drop);
    let _ = catch_unwind(AssertUnwindSafe(|| {
        let mut future = pin!(future);
        for _ in 0..polls {
            if future.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_ready() {
                break;
            }
        }
    }));
    PANIC_IN_DROP.set(0);
    DROPPED.take()
}

macro_rules! body {
    ($a:ident, $b:ident, $c:ident, $consume:ident, $panic:ident) => {{
        let _local = Tracked(10);
        let _ = (&$a, &$b, &$c);
        yield_now().await;
        if $consume {
            drop($b);
        }
        yield_now().await;
        if $panic {
            panic!("in the body");
        }
        let _last = Tracked(11);
    }};
}

fn main() {

    for consume in [false, true] {
        for panic in [false, true] {
            let ordinary = || {
                let (a, b, c) = (Tracked(1), Tracked(2), Tracked(3));
                async move { body!(a, b, c, consume, panic) }
            };
            let block = || {
                let (a, b, c) = (Tracked(1), Tracked(2), Tracked(3));
                #[durable]
                async move { body!(a, b, c, consume, panic) }
            };
            let closure = || {
                let (a, b, c) = (Tracked(1), Tracked(2), Tracked(3));
                (#[durable]
                async move || body!(a, b, c, consume, panic))()
            };
            /// Polls a future without panics, and forgets what it has dropped so far.
            fn advance<F: Future>(future: F, polls: u32) -> Pin<Box<F>> {
                let mut future = Box::pin(future);
                for _ in 0..polls {
                    assert!(poll(&mut future).is_pending());
                }
                DROPPED.take();
                future
            }

            for polls in 0..=3 {
                for panic_in_drop in [0, 1, 2, 3, 10, 11] {
                    // A second panic while unwinding would abort.
                    if panic && panic_in_drop != 0 {
                        continue;
                    }
                    let expected = run(ordinary(), polls, panic_in_drop);
                    for id in 1..=3 {
                        assert_eq!(expected.iter().filter(|&&other| other == id).count(), 1);
                    }
                    assert_eq!(run(block(), polls, panic_in_drop), expected);
                    assert_eq!(run(closure(), polls, panic_in_drop), expected);
                    for done in 0..=polls.min(2) {
                        let rest = polls - done;
                        let mut suspended = advance(block(), done);
                        let tokens = save(&mut suspended).unwrap();
                        let expected = run(suspended, rest, panic_in_drop);
                        let restored = restore(block(), tokens).unwrap();
                        // What the future that it replaces has captured.
                        DROPPED.take();
                        assert_eq!(run(restored, rest, panic_in_drop), expected);
                    }
                }
            }
        }
    }
}
