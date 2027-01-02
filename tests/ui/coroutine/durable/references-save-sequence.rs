// What is saved for a `#[durable]` future: all values that are needed, and the names of the
// references. Names of temporaries are not stable, so these get a placeholder.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ run-pass

#![feature(durable_coroutines)]

extern crate durable_rt;

use durable_rt::*;

#[durable(name = "child")]
async fn child(text: &String, n: u32) -> usize {
    yield_now().await;
    text.len() + n as usize
}

#[durable(name = "parent")]
async fn parent(outside: &u32, pair: (String, u32)) -> usize {
    let unused = "unused".to_owned();
    let mut sum = (&unused).len();
    let first = &pair.0;
    sum += child(first, 2).await;
    let values = &mut vec![*outside];
    values.push(child(&pair.0, 3).await as u32);
    sum + values.len()
}

#[durable(name = "root")]
async fn root(outside: u32) -> usize {
    parent(&outside, ("abc".to_owned(), 1)).await
}

/// The tokens of a suspended `root`, given those of `parent`.
fn in_root(parent: &[Token]) -> Vec<Token> {
    let start = [header("root", "parent"), field("outside"), Token::Int(5), field("<awaited>")];
    [&start, parent, &[Token::End]].concat()
}

fn main() {
    let mut future = Box::pin(root(5));
    assert_eq!(
        save_tokens(&mut future),
        [header("root", "<start>"), field("outside"), Token::Int(5), Token::End],
    );

    // `unused` still has to be dropped later. `first` is not needed anymore.
    assert!(poll(&mut future).is_pending());
    assert_eq!(
        save_tokens(&mut future),
        in_root(&[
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
        ]),
    );

    // `values` is the name of a reference to a temporary.
    assert!(poll(&mut future).is_pending());
    let tokens = save_tokens(&mut future);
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
        Token::End,
    ];
    assert!(tokens.ends_with(&child), "{tokens:#?}");

    assert!(poll(&mut future).is_ready());
    assert_eq!(save_tokens(&mut future), [header("root", "<done>"), Token::End]);
}
