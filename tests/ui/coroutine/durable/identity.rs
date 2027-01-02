// A state can only be restored as the same function with the same generic arguments and the same
// source.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ run-pass

#![feature(durable_coroutines)]
#![allow(unused_variables)]

extern crate durable_rt;

use std::pin::pin;

use durable_rt::*;

#[durable]
async fn first(x: u32) -> u32 {
    yield_now().await;
    x + 1
}

#[durable]
async fn second(x: u32) -> u32 {
    yield_now().await;
    x + 1
}

#[durable]
async fn generic<T: Durable<Refs = Owned>, const N: usize>(x: T) -> T {
    yield_now().await;
    x
}

struct Type<T>(T);

impl<'a, T> Type<&'a T> {
    #[durable]
    async fn method<U: Durable<Refs = Owned>>(x: U) -> U {
        yield_now().await;
        x
    }
}

trait Trait {
    #[durable]
    async fn provided(x: u32) -> u32 {
        yield_now().await;
        x
    }
}

impl Trait for String {}

mod v1 {
    use super::*;

    #[durable(name = "versioned")]
    pub async fn f<T: Durable<Refs = Owned>>(x: T, y: u32) -> u32 {
        yield_now().await;
        y
    }
}

mod v1_formatted {
    use super::*;

    /// Comments do not matter either.
    #[durable(name = "versioned")]
    #[inline]
    #[rustfmt::skip]
    pub async fn f < T : Durable < Refs = Owned > > ( x : T , y : u32 ) -> u32 {
        // yield!
        yield_now() . await /* done */ ; y
    }
}

mod v2 {
    use super::*;

    #[durable(name = "versioned")]
    pub async fn f<T: Durable<Refs = Owned>>(x: T, y: u32) -> u32 {
        yield_now().await;
        y + 1
    }
}

fn function(future: impl Durable<Refs = Owned>) -> String {
    let Token::Header { function, .. } = save(&mut pin!(future)).unwrap().swap_remove(0) else {
        unreachable!()
    };
    function
}

fn main() {
    let mut future = Box::pin(first(1));
    let unresumed = save(&mut future).unwrap();
    assert!(poll(&mut future).is_pending());
    let suspended = save(&mut future).unwrap();

    for tokens in [unresumed, suspended.clone()] {
        assert!(restore(first(0), tokens.clone()).is_ok());
        let error = Error::FunctionMismatch("identity::first".to_owned());
        assert_eq!(restore(second(0), tokens).err(), Some(error));
    }

    let tokens = save(&mut pin!(generic::<_, 1>(1u32))).unwrap();
    assert!(restore(generic::<_, 1>(0u32), tokens.clone()).is_ok());
    let error = Error::FunctionMismatch("identity::generic<u32, 1>".to_owned());
    assert_eq!(restore(generic::<_, 1>(0i32), tokens.clone()).err(), Some(error.clone()));
    assert_eq!(restore(generic::<_, 2>(0u32), tokens).err(), Some(error));

    // Lifetimes are left out.
    assert_eq!(
        function(Type::<&String>::method(Some(String::new()))),
        concat!(
            "identity::Type::<&'a T>::method",
            "<alloc::string::String, core::option::Option<alloc::string::String>>",
        ),
    );
    assert_eq!(function(String::provided(0)), "identity::Trait::provided<alloc::string::String>");
    assert_eq!(function(v1::f(0u32, 0)), "versioned<u32>");

    let tokens = save(&mut pin!(v1::f(0u32, 0))).unwrap();
    assert!(restore(v1_formatted::f(0u32, 0), tokens.clone()).is_ok());
    assert_eq!(restore(v2::f(0u32, 0), tokens).err(), Some(Error::SourceMismatch));

    // What is in the header is not everything.
    let replace = |from: Token, to: Token| {
        let mut tokens = suspended.clone();
        let index = tokens.iter().position(|token| *token == from).unwrap();
        tokens[index] = to;
        restore(first(0), tokens).err()
    };
    assert_eq!(replace(field("x"), field("y")), Some(Error::MissingField("x")));
    let Token::Header { function, source, .. } = suspended[0].clone() else { unreachable!() };
    for state in ["<poisoned>", "first", ""] {
        let header = Token::Header { function: function.clone(), source, state: state.to_owned() };
        let error = Error::UnknownState(state.to_owned());
        assert_eq!(replace(suspended[0].clone(), header), Some(error));
    }
}
