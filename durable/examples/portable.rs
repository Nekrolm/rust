//! Takes snapshots on one platform and restores them on another one, see `portable.sh`.
//!
//! - `portable save <polls>` prints a snapshot after the given number of polls in hexadecimal.
//!   With 10 added to it this is a future that holds references.
//! - `portable finish <snapshot>` runs it to completion and prints the result.
//!
//! For WebAssembly there is no `main`, but the same as functions.

#![feature(durable_coroutines, stmt_expr_attributes)]

use std::pin::Pin;
use std::task::{Context, Poll};

use durable::Error;
use serde::{Deserialize, Serialize};

/// Unlike a timer this needs nothing from the platform.
#[derive(Serialize, Deserialize)]
struct Pause(bool);

fn pause() -> Pause {
    Pause(false)
}

impl Future for Pause {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            return Poll::Ready(());
        }
        self.0 = true;
        Poll::Pending
    }
}

#[derive(Serialize, Deserialize)]
struct Item {
    name: String,
    price: u64,
    weight: f64,
}

#[durable]
async fn price(name: String) -> Item {
    pause().await;
    let price = name.len() as u64 * 10;
    Item { name, price, weight: 0.1 }
}

#[durable]
async fn order(customer: String, names: Vec<String>, limit: usize, note: Option<String>) -> String {
    let mut items: Vec<Item> = Vec::new();
    let mut i = 0;
    while i < names.len() && i < limit {
        let item = price(names[i].clone()).await;
        items.push(item);
        i += 1;
    }

    let mut log = String::new();
    if limit > 1
        && let Some(note) = note
    {
        log.push_str(&{ note });
        pause().await;
    }

    let total: u64 = items.iter().map(|item| item.price).sum();
    let weight: f64 = items.iter().map(|item| item.weight).sum();
    let count = items.len();
    let receipt = #[durable]
    async move {
        pause().await;
        format!("{customer} paid {total} for {count} items, {weight} kg [{log}]")
    };
    receipt.await
}

struct Shop {
    factor: u64,
}

impl Shop {
    #[durable]
    async fn add(&self, items: &mut Vec<Item>, name: &String) -> u64 {
        let item = price(name.clone()).await;
        items.push(Item { price: item.price * self.factor, ..item });
        let item = &items[items.len() - 1];
        item.price
    }

    /// The same as `order`, but with references that are alive while it is suspended.
    #[durable]
    async fn order(&self, customer: String, names: Vec<String>, note: Option<String>) -> String {
        let mut items: Vec<Item> = Vec::new();
        let list = &mut items;
        let mut totals = Vec::new();
        let mut i = 0;
        while i < names.len() {
            let name = names[i].clone();
            totals.push(self.add(list, &name).await);
            i += 1;
        }
        let total: u64 = totals.iter().sum();
        let Some(log) = &note else { return String::new() };
        let count = &list.len();
        pause().await;
        let weight: f64 = list.iter().map(|item| item.weight).sum();
        let customer = &customer;
        pause().await;
        format!("{customer} paid {total} for {count} items, {weight} kg [{log}]")
    }
}

static SHOP: Shop = Shop { factor: 1 };

/// This owns everything but the shop, so it can be saved.
#[durable]
async fn order_from_shop(customer: String, names: Vec<String>, note: Option<String>) -> String {
    SHOP.order(customer, names, note).await
}

const POLLS: u32 = 5;
const WITH_REFERENCES: u32 = 10;

fn save(polls: u32) -> Result<Vec<u8>, Error> {
    let names = vec!["tea".to_owned(), "coffee".to_owned()];
    if polls >= WITH_REFERENCES {
        let mut future =
            Box::pin(order_from_shop("Ann".to_owned(), names, Some("gift".to_owned())));
        for poll in WITH_REFERENCES + 1..=polls {
            assert_eq!(durable::poll_once(&mut future).is_ready(), poll == WITH_REFERENCES + POLLS);
        }
        return durable::save(future.as_mut());
    }
    let mut future = Box::pin(order("Ann".to_owned(), names, 5, Some("gift".to_owned())));
    for poll in 1..=polls {
        assert_eq!(durable::poll_once(&mut future).is_ready(), poll == POLLS);
    }
    durable::save(future.as_mut())
}

fn finish(snapshot: &[u8]) -> Result<String, Error> {
    match unsafe { durable::restore_like(order, snapshot) } {
        Err(Error::FunctionMismatch { .. }) => {
            Ok(run(unsafe { durable::restore_like(order_from_shop, snapshot)? }))
        }
        future => Ok(run(future?)),
    }
}

fn run<F: Future + Unpin>(mut future: F) -> F::Output {
    loop {
        if let Poll::Ready(result) = durable::poll_once(&mut future) {
            return result;
        }
    }
}

#[cfg(not(target_family = "wasm"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match &*args.iter().map(|arg| &**arg).collect::<Vec<_>>() {
        ["save", polls] => {
            let snapshot = save(polls.parse()?)?;
            println!("{}", snapshot.iter().map(|byte| format!("{byte:02x}")).collect::<String>());
        }
        ["finish", snapshot] => {
            let bytes = snapshot.as_bytes().chunks(2);
            let bytes = bytes.map(|byte| Ok(u8::from_str_radix(str::from_utf8(byte)?, 16)?));
            println!(
                "{}",
                finish(&bytes.collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?)?
            );
        }
        _ => return Err("usage: portable (save <polls> | finish <snapshot>)".into()),
    }
    Ok(())
}

#[cfg(target_family = "wasm")]
fn main() {}

#[cfg(target_family = "wasm")]
mod exports {
    /// Returns the address and the length of bytes that are never freed.
    fn leak(bytes: Vec<u8>) -> u64 {
        let bytes = bytes.leak();
        (bytes.as_ptr() as u64) << 32 | bytes.len() as u64
    }

    #[unsafe(no_mangle)]
    extern "C" fn alloc(len: usize) -> *mut u8 {
        vec![0; len].leak().as_mut_ptr()
    }

    #[unsafe(no_mangle)]
    extern "C" fn save(polls: u32) -> u64 {
        leak(super::save(polls).unwrap())
    }

    #[unsafe(no_mangle)]
    unsafe extern "C" fn finish(snapshot: *const u8, len: usize) -> u64 {
        let snapshot = unsafe { std::slice::from_raw_parts(snapshot, len) };
        leak(match super::finish(snapshot) {
            Ok(result) => result.into_bytes(),
            Err(error) => format!("error: {error}").into_bytes(),
        })
    }
}
