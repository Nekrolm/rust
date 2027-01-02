// What is saved in each state of a durable future. This is the same for all build options,
// including the hash of the source.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ revisions: debug release no_checks abort
//@[debug] compile-flags: -Coverflow-checks=on
//@[release] compile-flags: -Copt-level=3
//@[no_checks] compile-flags: -Coverflow-checks=off -Cmetadata=other
//@[abort] compile-flags: -Cpanic=abort -Coverflow-checks=on
//@[abort] no-prefer-dynamic
//@ run-pass

#![feature(durable_coroutines)]

extern crate durable_rt;

use std::ops::DerefMut;
use std::pin::{Pin, pin};
use std::task::Poll;

use Token::{End, Header, Int};
use durable_rt::*;

#[durable]
async fn inner(x: u32) -> u32 {
    yield_now().await;
    x + 1
}

#[durable]
async fn outer(name: String, x: u32) -> String {
    let first = inner(x).await;
    let owned = format!("{name}{first}");
    yield_now().await;
    format!("{owned}{x}")
}

#[durable]
async fn conditional(name: String, consume: bool) -> usize {
    if consume {
        drop(name);
    }
    yield_now().await;
    0
}

/// Sorts the fields, because their order does not matter.
fn sorted<P>(future: &mut Pin<P>) -> Vec<(String, Vec<Token>)>
where
    P: DerefMut<Target: Durable<Refs = Owned>>,
{
    let tokens = save_tokens(future);
    let mut depth = 0;
    let mut fields: Vec<(String, Vec<Token>)> = Vec::new();
    for token in &tokens[1..tokens.len() - 1] {
        match token {
            Token::Field(name) if depth == 0 => {
                fields.push((name.clone(), Vec::new()));
                continue;
            }
            Token::Moved(name) if depth == 0 => fields.push((name.clone(), Vec::new())),
            Header { .. } => depth += 1,
            End => depth -= 1,
            _ => {}
        }
        fields.last_mut().unwrap().1.push(token.clone());
    }
    fields.sort_by(|(a, _), (b, _)| a.cmp(b));
    fields.insert(0, (String::new(), vec![tokens[0].clone()]));
    fields
}

fn expect<P>(future: &mut Pin<P>, header: Token, fields: &[(&str, &[Token])])
where
    P: DerefMut<Target: Durable<Refs = Owned>>,
{
    let mut expected = vec![(String::new(), vec![header])];
    expected.extend(fields.iter().map(|(name, tokens)| (name.to_string(), tokens.to_vec())));
    assert_eq!(sorted(future), expected);
}

fn main() {
    let mut future = Box::pin(outer("a".to_owned(), 7));
    let header_of_start = header("save_sequence::outer", "<start>");
    let start = [header_of_start, field("name"), str("a"), field("x"), Int(7), End];
    assert_eq!(save_tokens(&mut future), start);
    // Saving does not change anything.
    assert_eq!(save_tokens(&mut future), start);

    assert!(poll(&mut future).is_pending());
    // The order of the fields of `inner` is up to the compiler.
    let inner_state = sorted_inner();
    let fields = sorted(&mut future);
    assert_eq!(fields[0].1, [header("save_sequence::outer", "inner")]);
    let names: Vec<_> = fields[1..].iter().map(|(name, _)| &**name).collect();
    assert_eq!(names, ["<awaited>", "name", "x"]);
    assert_eq!(fields[1].1, inner_state);

    // `name` is not needed anymore, but it is still dropped later.
    assert!(poll(&mut future).is_pending());
    expect(
        &mut future,
        header("save_sequence::outer", "yield_now"),
        &[
            ("<awaited>", &[Int(1)]),
            ("name", &[str("a")]),
            ("owned", &[str("a8")]),
            ("x", &[Int(7)]),
        ],
    );

    assert_eq!(poll(&mut future), Poll::Ready("a87".to_owned()));
    assert_eq!(save_tokens(&mut future), [header("save_sequence::outer", "<done>"), End]);

    // A value that has been moved is marked.
    let mut future = Box::pin(conditional("a".to_owned(), false));
    assert!(poll(&mut future).is_pending());
    let conditional_header = header("save_sequence::conditional", "yield_now");
    let awaited: (&str, &[Token]) = ("<awaited>", &[Int(1)]);
    expect(&mut future, conditional_header.clone(), &[awaited, ("name", &[str("a")])]);
    let mut future = Box::pin(conditional("a".to_owned(), true));
    assert!(poll(&mut future).is_pending());
    let moved = Token::Moved("name".to_owned());
    expect(&mut future, conditional_header, &[awaited, ("name", &[moved])]);

    let Header { source, .. } = save(&mut pin!(inner(0))).unwrap()[0] else { unreachable!() };
    assert_eq!(source, SOURCE_OF_INNER, "{source:#x}");
}

const SOURCE_OF_INNER: u128 = 0x60897a8b09f2d2f7757cd53f63d51dda;

fn sorted_inner() -> Vec<Token> {
    let mut future = Box::pin(inner(7));
    assert!(poll(&mut future).is_pending());
    save_tokens(&mut future)
}
