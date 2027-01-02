// Everything in a pinned future is dropped exactly once, no matter where restoring it fails.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ run-pass

#![feature(durable_coroutines)]

extern crate durable_rt;

use std::cell::Cell;

use durable_rt::*;

thread_local!(static ALIVE: Cell<i32> = Cell::new(0));

struct Counted(u32);

impl Counted {
    fn new(value: u32) -> Self {
        ALIVE.set(ALIVE.get() + 1);
        Counted(value)
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        ALIVE.set(ALIVE.get() - 1);
    }
}

unsafe impl Durable for Counted {
    type Refs = Owned;

    unsafe fn save(this: *const Self, out: &mut dyn Sink) -> Result<(), Error> {
        unsafe { Durable::save(&raw const (*this).0, out) }
    }

    unsafe fn attach(_: *mut Self) -> Result<(), Error> {
        Ok(())
    }

    unsafe fn restore(slot: *mut Self, src: &mut dyn Source) -> Result<(), Error> {
        unsafe {
            let value = restore_value(src)?;
            slot.write(Counted::new(value));
        }
        Ok(())
    }
}

#[durable]
async fn inner(value: &Counted, owned: Counted) -> u32 {
    yield_now().await;
    value.0 + owned.0
}

#[durable]
async fn outer(argument: Counted, external: &Option<Counted>, flag: bool) -> u32 {
    let local = Counted::new(2);
    let r = &local;
    if flag {
        drop(argument);
    }
    let Some(external) = external else { return 0 };
    let sum = inner(r, Counted::new(3)).await;
    sum + inner(external, Counted::new(4)).await + local.0
}

fn main() {
    let external = Some(Counted::new(5));
    for flag in [false, true] {
        for polls in 0..3 {
            let new = || outer(Counted::new(1), &external, flag);
            let mut future = Box::pin(new());
            for _ in 0..polls {
                assert!(poll(&mut future).is_pending());
            }
            let tokens = save(&mut future).unwrap();
            drop(future);
            assert_eq!(ALIVE.get(), 1);

            for len in 0..tokens.len() {
                assert!(restore(new(), tokens[..len].to_vec()).is_err());
                assert_eq!(ALIVE.get(), 1);
            }

            let mut future = restore(new(), tokens.clone()).unwrap();
            if polls == 1 {
                drop(future);
                assert_eq!(ALIVE.get(), 1);
                future = restore(new(), tokens.clone()).unwrap();
            }
            assert_eq!(finish(future.as_mut()), 5 + 9 + 2);
            assert_eq!(ALIVE.get(), 1);

            // This fails after all values have been restored.
            if polls > 0 {
                let error = restore(outer(Counted::new(1), &None, flag), tokens).err();
                assert_eq!(error, Some(Error::ReferenceChanged("external.Some.0".to_owned())));
                assert_eq!(ALIVE.get(), 1);
            }
        }
    }
}
