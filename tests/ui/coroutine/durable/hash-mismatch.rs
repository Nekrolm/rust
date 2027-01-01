// A state can only be restored as the same function with the same generic arguments.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ run-pass

#![feature(durable_coroutines)]

extern crate durable_rt;

use durable_rt::*;

#[durable]
async fn first(x: u32) -> u32 {
    yield_now().await;
    x + 1
}

// Same layout, different code.
#[durable]
async fn second(x: u32) -> u32 {
    yield_now().await;
    x + 2
}

#[durable]
async fn generic<T: Durable>(x: T) -> T {
    yield_now().await;
    x
}

fn hash(tokens: &[Token]) -> u128 {
    let Token::Header(hash, _) = tokens[0] else { unreachable!() };
    hash
}

fn main() {
    let mut future = first(1);
    let unresumed = save(&future).unwrap();
    assert!(poll(&mut future).is_pending());
    let suspended = save(&future).unwrap();
    assert_eq!(hash(&unresumed), hash(&suspended));

    for tokens in [unresumed, suspended.clone()] {
        assert!(restore(|| first(0), tokens.clone()).is_ok());
        assert_eq!(restore(|| second(0), tokens).err(), Some(Error::HashMismatch));
    }

    let tokens = save(&generic(1u32)).unwrap();
    assert!(restore(|| generic(0u32), tokens.clone()).is_ok());
    assert_eq!(restore(|| generic(0i32), tokens).err(), Some(Error::HashMismatch));

    // The hash is not everything: the number of the state is checked too.
    for state in [2, 4, u32::MAX] {
        let mut tokens = suspended.clone();
        tokens[0] = Token::Header(hash(&tokens), state);
        assert_eq!(restore(|| first(0), tokens).err(), Some(Error::InvalidState(state)));
    }
}
