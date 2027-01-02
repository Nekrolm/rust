// Async blocks can be durable as well. What they capture is saved like the arguments of a function.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ revisions: debug release next
//@ ignore-compare-mode-next-solver (explicit revisions)
//@[debug] compile-flags: -Zvalidate-mir
//@[release] compile-flags: -Copt-level=3
//@[next] compile-flags: -Zvalidate-mir -Znext-solver
//@ run-pass

#![feature(durable_coroutines, stmt_expr_attributes)]

extern crate durable_rt;

use durable_rt::*;

type Names<'a> = (&'a str, &'a [&'a str]);

/// Checks all round trips, and the names of what is saved in each state.
fn check<F>(make: impl Fn() -> F, expected: &[Names<'_>])
where
    F: Future<Output: PartialEq + std::fmt::Debug> + Durable<Refs = Owned>,
{
    assert_eq!(check_round_trips(&make), expected.len() - 1);
    let mut future = Box::pin(make());
    for (index, &(expected_state, expected_fields)) in expected.iter().enumerate() {
        let (state, mut fields) = names(&mut future);
        fields.sort();
        assert_eq!(state, expected_state);
        assert_eq!(fields, expected_fields);
        assert_eq!(poll(&mut future).is_ready(), index + 1 == expected.len());
    }
}

fn captures() {
    let make = || {
        let text = String::from("a");
        let count = 2u32;
        let unused = 3u32;
        let future = #[durable]
        async move {
            yield_now().await;
            let len = text.len() as u32;
            yield_now().await;
            (text, len + count)
        };
        let _ = unused;
        future
    };
    let suspended: &[&str] = &["<awaited>", "count", "text"];
    check(
        make,
        &[
            ("<start>", &["count", "text"]),
            ("yield_now#1", suspended),
            ("yield_now#2", &["<awaited>", "count", "len", "text"]),
        ],
    );
    assert_eq!(finish(make()), ("a".to_owned(), 3));
}

// Without `move`, this is fine as long as everything is moved into the block anyway.
fn without_move() {
    let make = || {
        let text = String::from("a");
        #[durable]
        async {
            yield_now().await;
            text
        }
    };
    check(make, &[("<start>", &["text"]), ("yield_now", &["<awaited>", "text"])]);
}

// A captured variable that has been moved is not saved.
fn moved() {
    let make = || {
        let text = String::from("a");
        #[durable]
        async move {
            let len = text.len();
            drop(text);
            yield_now().await;
            len
        }
    };
    check(make, &[("<start>", &["text"]), ("yield_now", &["<awaited>", "len"])]);
}

fn conditionally_moved() {
    for consume in [false, true] {
        let make = || {
            let text = String::from("a");
            let pair = (String::from("b"), String::from("c"));
            #[durable]
            async move {
                let mut all = String::new();
                if consume {
                    all.push_str(&{ text });
                    let (b, c) = pair;
                    all.push_str(&b);
                    all.push_str(&c);
                }
                yield_now().await;
                all
            }
        };
        assert_eq!(check_round_trips(make), 1);
        assert_eq!(finish(make()), if consume { "abc" } else { "" });
    }
}

// Captured variables can be changed, and initialized again after they have been moved.
fn assigned() {
    let make = || {
        let mut count = 0u32;
        let mut text = String::from("a");
        #[durable]
        async move {
            let mut all = Vec::new();
            while count < 3 {
                yield_now().await;
                all.push(text);
                text = format!("b{count}");
                count += 1;
            }
            (all, text)
        }
    };
    assert_eq!(check_round_trips(make), 3);
    let all = ["a", "b0", "b1"].map(String::from).to_vec();
    assert_eq!(finish(make()), (all, "b2".to_owned()));
}

// Only the fields that are used are captured, each of them on its own.
fn disjoint_fields() {
    struct Fields {
        a: String,
        b: (u32, u32),
        _not_durable: *const (),
    }

    let make = || {
        let fields = Fields { a: String::from("a"), b: (1, 2), _not_durable: &() };
        #[durable]
        async move {
            yield_now().await;
            format!("{}{}", fields.a, fields.b.1)
        }
    };
    check(
        make,
        &[
            ("<start>", &["fields__a", "fields__b__1"]),
            ("yield_now", &["<awaited>", "fields__a", "fields__b__1"]),
        ],
    );
}

// A captured variable is not confused with others that have the same name.
fn shadowed() {
    let make = || {
        let x = 1u32;
        #[durable]
        async move {
            let y = x + 1;
            {
                let x = String::from("inner");
                yield_now().await;
                drop(x);
            }
            x + y
        }
    };
    check(make, &[("<start>", &["x"]), ("yield_now", &["<awaited>", "x#1", "x#2", "y"])]);
}

#[durable]
async fn function(x: u32) -> u32 {
    yield_now().await;
    x + 1
}

fn nested() {
    let make = || {
        let x = 1u32;
        #[durable]
        async move {
            let inner = #[durable]
            async move { function(x).await + x };
            inner.await + x
        }
    };
    check(make, &[("<start>", &["x"]), ("inner", &["<awaited>", "x"])]);
    assert_eq!(finish(make()), 4);
}

#[durable]
async fn in_function(x: String) -> String {
    // Without the parentheses this would be an attribute of `.await`.
    let y = (#[durable]
    async {
        yield_now().await;
        x
    })
    .await;
    yield_now().await;
    y
}

fn generic<T: Durable<Refs = Owned>, const N: usize>(
    x: T,
) -> impl Future<Output = (T, usize)> + Durable<Refs = Owned> {
    #[durable]
    async move {
        yield_now().await;
        (x, N)
    }
}

// The body does not have to be suspended at all.
fn trivial() {
    assert_eq!(check_round_trips(|| #[durable] async { 1 }), 0);
    let text = String::from("a");
    let make = || {
        let text = text.clone();
        #[durable]
        async move { text }
    };
    assert_eq!(check_round_trips(make), 0);
}

fn main() {
    captures();
    without_move();
    moved();
    conditionally_moved();
    assigned();
    disjoint_fields();
    shadowed();
    nested();
    trivial();
    assert_eq!(check_round_trips(|| in_function("a".to_owned())), 2);
    assert_eq!(check_round_trips(|| generic::<_, 3>("a".to_owned())), 1);
}
