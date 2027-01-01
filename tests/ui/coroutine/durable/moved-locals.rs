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
}
