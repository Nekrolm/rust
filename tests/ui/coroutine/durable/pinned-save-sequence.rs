// What is saved for a `#[durable(pinned)]` future: all values that are needed, and the names of the
// references. Names of temporaries are not stable, so these get a placeholder.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ run-pass

#![feature(durable_coroutines)]

extern crate durable_rt;

use durable_rt::*;

#[durable(pinned, name = "child")]
async fn child(text: &String, n: u32) -> usize {
    yield_now().await;
    text.len() + n as usize
}

#[durable(pinned, name = "parent")]
async fn parent(outside: &u32, pair: (String, u32)) -> usize {
    let unused = "unused".to_owned();
    let mut sum = (&unused).len();
    let first = &pair.0;
    sum += child(first, 2).await;
    let values = &mut vec![*outside];
    values.push(child(&pair.0, 3).await as u32);
    sum + values.len()
}

fn main() {
    let outside = 5;
    let mut future = Box::pin(parent(&outside, ("abc".to_owned(), 1)));
    assert_eq!(
        save_pinned_tokens(future.as_mut()),
        [
            header("parent", "<start>"),
            field("pair"),
            str("abc"),
            Token::Int(1),
            Token::End,
        ],
    );

    // `unused` still has to be dropped later. `first` is not needed anymore.
    assert!(poll_pinned(future.as_mut()).is_pending());
    assert_eq!(
        save_pinned_tokens(future.as_mut()),
        [
            header("parent", "child#1"),
            field("pair"),
            str("abc"),
            Token::Int(1),
            field("unused"),
            str("unused"),
            field("sum"),
            Token::Int(6),
            field("<awaited>"),
            header("child", "yield_now"),
            field("n"),
            Token::Int(2),
            field("<awaited>"),
            Token::Int(1),
            reference("text", "text"),
            Token::End,
            reference("outside", "outside"),
            Token::End,
        ],
    );

    // `values` is the name of a reference to a temporary.
    assert!(poll_pinned(future.as_mut()).is_pending());
    let tokens = save_pinned_tokens(future.as_mut());
    let child = [
        header("child", "yield_now"),
        field("n"),
        Token::Int(3),
        field("<awaited>"),
        Token::Int(1),
        reference("text", "text"),
        Token::End,
        reference("values", "<temp>"),
        Token::End,
    ];
    assert!(tokens.ends_with(&child), "{tokens:#?}");

    assert!(poll_pinned(future.as_mut()).is_ready());
    assert_eq!(save_pinned_tokens(future.as_mut()), [header("parent", "<done>"), Token::End]);
}
