// Locals that have been moved, or may have been moved, before the future is suspended.
//@ edition: 2024
//@ aux-build: durable_rt.rs
//@ run-pass
//@ compile-flags: -Zvalidate-mir

#![feature(durable_coroutines)]

extern crate durable_rt;

use durable_rt::*;

#[durable]
async fn maybe_moved(a: String, b: String, which: u32) -> String {
    let mut log = String::new();
    if which == 0 {
        log.push_str(&{ a });
    } else if which == 1 {
        log.push_str(&{ b });
    }
    yield_now().await;
    log
}

// If `len` panicked then `value` would have to be dropped, but during the `.await` it is gone.
#[durable]
async fn used_then_moved(value: String) -> String {
    let len = value.len();
    let other = { value };
    yield_now().await;
    format!("{other}{len}")
}

// The flag for `value` has to survive more than one suspension.
#[durable]
async fn reinitialized(count: u32) -> String {
    let mut value = String::from("x");
    let mut log = String::new();
    let mut i = 0;
    while i < count {
        if i % 2 == 0 {
            log.push_str(&{ value });
            yield_now().await;
            value = i.to_string();
        }
        yield_now().await;
        i += 1;
    }
    log.push_str(&value);
    log
}

#[durable]
async fn late_init(init: bool) -> u32 {
    let value: String;
    if init {
        value = String::from("late");
        yield_now().await;
        return value.len() as u32;
    }
    yield_now().await;
    0
}

// The scrutinee is moved into the bindings. What is left of it must not prevent saving.
#[durable]
async fn matched(value: Result<String, u32>) -> String {
    match value {
        Ok(ok) => {
            yield_now().await;
            ok
        }
        Err(err) => {
            yield_now().await;
            err.to_string()
        }
    }
}

#[durable]
async fn if_let(value: Option<String>) -> String {
    let mut log = String::new();
    if let Some(value) = value {
        yield_now().await;
        log.push_str(&value);
    }
    yield_now().await;
    log
}

// Like above, but the values are in a loop, and have to be usable again after they were moved.
#[durable]
async fn moved_in_loop(mut value: Option<String>, count: u32) -> String {
    let mut log = String::new();
    let mut i = 0;
    while i < count {
        let pair = (i.to_string(), Some(i.to_string()));
        yield_now().await;
        if let Some(value) = value {
            yield_now().await;
            log.push_str(&value);
        }
        yield_now().await;
        value = if i % 2 == 0 { Some(log.clone()) } else { None };
        let (a, b) = pair;
        yield_now().await;
        log.push_str(&a);
        if let Some(b) = b {
            yield_now().await;
            log.push_str(&b);
        }
        yield_now().await;
        i += 1;
    }
    yield_now().await;
    log + value.as_deref().unwrap_or("none")
}

#[durable]
async fn popped(mut values: Vec<String>) -> String {
    let mut log = String::new();
    while let Some(value) = values.pop() {
        yield_now().await;
        log.push_str(&value);
    }
    if let Some(value) = Some(log.clone()).filter(|log| !log.is_empty()) {
        yield_now().await;
        log.push_str(&value);
    }
    yield_now().await;
    log
}

#[durable]
async fn fallible(fail: bool) -> Result<String, String> {
    #[durable]
    async fn inner(fail: bool) -> Result<String, String> {
        yield_now().await;
        if fail { Err("failed".to_owned()) } else { Ok("ok".to_owned()) }
    }
    let first = inner(false).await?;
    let second = inner(fail).await?;
    yield_now().await;
    Ok(first + &second)
}

// Destructuring moves all parts, so the whole is gone as well.
#[durable]
async fn destructured(a: String, b: String) -> String {
    let pair = (a, b);
    let (a, b) = pair;
    yield_now().await;
    a + &b
}

// Whether `pair` is intact or empty is only known at run time.
#[durable]
async fn maybe_destructured(pair: (String, String), c: bool) -> String {
    let mut log = String::new();
    if c {
        let (a, b) = pair;
        log = a + &b;
    }
    yield_now().await;
    yield_now().await;
    log
}

// As above, but there are also paths on which it is moved as a whole.
#[durable]
async fn moved_somehow(array: [String; 2], which: u32) -> String {
    let mut log = String::new();
    if which == 0 {
        let [a, b] = array;
        log = a + &b;
    } else if which == 1 {
        log = { array }.concat();
    }
    yield_now().await;
    log
}

// The other variant has contents as well, but it is not active if these have been moved.
#[durable]
async fn maybe_matched(value: Result<String, String>, c: bool) -> String {
    let mut log = String::new();
    if c && let Ok(ok) = value {
        log = ok;
    }
    yield_now().await;
    log
}

#[durable]
async fn nested(value: Option<(String, Result<String, Vec<u8>>)>, c: bool) -> String {
    let mut log = String::new();
    if c && let Some((a, Ok(b))) = value {
        yield_now().await;
        log = a + &b;
    }
    yield_now().await;
    log
}

// The value is either kept or taken, and sometimes replaced.
#[durable]
async fn maybe_matched_in_loop(mut value: Option<String>, count: u32) -> String {
    let mut log = String::new();
    let mut i = 0;
    while i < count {
        let pair = (i.to_string(), i.to_string());
        if i % 3 == 0 {
            let (a, b) = pair;
            log.push_str(&a);
            yield_now().await;
            log.push_str(&b);
        }
        yield_now().await;
        if i % 2 == 0
            && let Some(taken) = value
        {
            log.push_str(&taken);
            yield_now().await;
            value = if i % 4 == 0 { Some(log.clone()) } else { None };
        }
        yield_now().await;
        i += 1;
    }
    log + value.as_deref().unwrap_or("none")
}

fn main() {
    let a = || "a".to_owned();
    let b = || "b".to_owned();
    for which in 0..3 {
        assert_eq!(check_round_trips(|| maybe_moved(a(), b(), which)), 1);
    }
    assert_eq!(check_round_trips(|| used_then_moved(a())), 1);
    assert_eq!(check_round_trips(|| reinitialized(5)), 5 + 3);
    assert_eq!(check_round_trips(|| late_init(true)), 1);
    assert_eq!(check_round_trips(|| late_init(false)), 1);
    assert_eq!(check_round_trips(|| matched(Ok(a()))), 1);
    assert_eq!(check_round_trips(|| matched(Err(1))), 1);
    assert_eq!(check_round_trips(|| if_let(Some(a()))), 2);
    assert_eq!(check_round_trips(|| if_let(None)), 1);
    assert_eq!(check_round_trips(|| moved_in_loop(None, 3)), 3 * 5 + 1 + 1);
    assert_eq!(check_round_trips(|| moved_in_loop(Some(a()), 3)), 3 * 5 + 2 + 1);
    assert_eq!(check_round_trips(|| popped(vec![a(), b()])), 4);
    assert_eq!(check_round_trips(|| popped(vec![])), 1);
    assert_eq!(check_round_trips(|| fallible(false)), 3);
    assert_eq!(check_round_trips(|| fallible(true)), 2);
    assert_eq!(check_round_trips(|| destructured(a(), b())), 1);
    for c in [false, true] {
        assert_eq!(check_round_trips(|| maybe_destructured((a(), b()), c)), 2);
        for value in [Ok(a()), Err(b())] {
            assert_eq!(check_round_trips(|| maybe_matched(value.clone(), c)), 1);
        }
        for value in [None, Some((a(), Ok(b()))), Some((a(), Err(vec![1])))] {
            let suspended = if c && matches!(value, Some((_, Ok(_)))) { 2 } else { 1 };
            assert_eq!(check_round_trips(|| nested(value.clone(), c)), suspended);
        }
    }
    for which in 0..3 {
        assert_eq!(check_round_trips(|| moved_somehow([a(), b()], which)), 1);
    }
    check_round_trips(|| maybe_matched_in_loop(None, 5));
    check_round_trips(|| maybe_matched_in_loop(Some(a()), 5));
}
