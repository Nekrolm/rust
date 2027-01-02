//! Futures that hold references while they are suspended.

#![feature(durable_coroutines)]

use std::mem::MaybeUninit;
use std::pin::{Pin, pin};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::{Context, Poll};

use durable::{
    Durable, Error, Owned, block_on, block_on_with_checkpoints, poll_once, restore_compatible_like,
    restore_in_place, restore_like, save,
};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct Yield(bool);

pub fn pause() -> Yield {
    Yield(false)
}

impl Future for Yield {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            return Poll::Ready(());
        }
        self.0 = true;
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Order {
    customer: String,
    items: Vec<(String, u32)>,
}

/// This is not serializable.
struct Shop {
    prices: [u32; 2],
    log: AtomicU32,
}

impl Shop {
    #[durable]
    async fn price(&self, name: &String) -> u32 {
        pause().await;
        self.log.fetch_add(1, Ordering::Relaxed);
        self.prices[name.len() % 2]
    }

    #[durable]
    async fn checkout(&self, order: &mut Order) -> u32 {
        let mut sum = 0;
        let mut i = 0;
        while i < order.items.len() {
            let name = order.items[i].0.clone();
            let price = self.price(&name).await;
            let items = &mut order.items;
            items[i].1 = price;
            pause().await;
            sum += items[i].1;
            i += 1;
        }
        sum
    }

    #[durable]
    async fn process(&self, mut order: Order) -> Vec<String> {
        let sum = self.checkout(&mut order).await;
        let customer = &order.customer;
        let mut lines = vec![format!("{customer}: {sum}")];
        lines.push(self.price(customer).await.to_string());
        lines
    }
}

static SHOP: Shop = Shop { prices: [3, 5], log: AtomicU32::new(0) };

#[durable]
async fn process(order: Order) -> Vec<String> {
    SHOP.process(order).await
}

fn order() -> Order {
    let items = ["tea", "milk"].map(|name| (name.to_owned(), 0)).to_vec();
    Order { customer: "Ann".to_owned(), items }
}

#[test]
fn every_suspension_point() {
    let expected = block_on(process(order()));
    assert_eq!(expected, ["Ann: 8", "5"]);

    let mut snapshots = Vec::new();
    let result = block_on_with_checkpoints(pin!(process(order())), |snapshot| {
        snapshots.push(snapshot.to_vec());
        Ok::<_, Error>(())
    });
    assert_eq!(result.unwrap(), expected);
    assert_eq!(snapshots.len(), 5);

    for snapshot in snapshots {
        let mut future = unsafe { restore_like(process, &snapshot).unwrap() };
        assert_eq!(save(future.as_mut()).unwrap(), snapshot);
        assert_eq!(block_on(future), expected);

        let mut slot = pin!(MaybeUninit::uninit());
        let future = unsafe { restore_in_place(slot.as_mut(), process, &snapshot).unwrap() };
        unsafe { drop_after(future, |future| assert_eq!(block_on(future), expected)) };
    }
}

unsafe fn drop_after<F>(mut future: Pin<&mut F>, f: impl FnOnce(Pin<&mut F>)) {
    f(future.as_mut());
    unsafe { std::ptr::drop_in_place(future.get_unchecked_mut()) };
}

#[test]
fn errors() {
    let mut future = Box::pin(process(order()));
    assert!(poll_once(&mut future).is_pending());
    let snapshot = save(future.as_mut()).unwrap();

    for len in 0..snapshot.len() {
        let result = unsafe { restore_like(process, &snapshot[..len]) };
        assert!(matches!(result.err(), Some(Error::UnexpectedEnd)));
    }
    let long = [&snapshot[..], &[0]].concat();
    let result = unsafe { restore_like(process, &long) };
    assert!(matches!(result.err(), Some(Error::TrailingBytes(1))));
    let result = unsafe { restore_like(fails, &snapshot) };
    assert!(matches!(result.err(), Some(Error::FunctionMismatch { .. })));

    // This one is still intact.
    assert_eq!(block_on(future), ["Ann: 8", "5"]);
}

// What is changed through a reference has to be in the same state as the future that has changed it.
#[durable]
async fn drain(queue: &mut Vec<String>, done: &mut Vec<String>) {
    while let Some(job) = queue.pop() {
        pause().await;
        done.push(job);
        pause().await;
    }
}

#[durable]
async fn run_queue(mut queue: Vec<String>) -> (Vec<String>, usize) {
    let mut done = Vec::new();
    drain(&mut queue, &mut done).await;
    (done, queue.len())
}

#[test]
fn queue() {
    let jobs = || ["a", "b", "c"].map(str::to_owned).to_vec();
    let mut snapshots = vec![save(pin!(run_queue(jobs()))).unwrap()];
    let result = block_on_with_checkpoints(pin!(run_queue(jobs())), |snapshot| {
        snapshots.push(snapshot.to_vec());
        Ok::<_, Error>(())
    });
    let expected = (["c", "b", "a"].map(str::to_owned).to_vec(), 0);
    assert_eq!(result.unwrap(), expected);
    assert_eq!(snapshots.len(), 7);
    for snapshot in snapshots {
        assert_eq!(block_on(unsafe { restore_like(run_queue, &snapshot).unwrap() }), expected);
    }
}

// A resource for the whole process.
static LAZY_SHOP: LazyLock<Shop> =
    LazyLock::new(|| Shop { prices: [1, 2], log: AtomicU32::new(0) });

#[durable]
async fn lazy_price(shop: &LazyLock<Shop>, name: String) -> u32 {
    pause().await;
    shop.prices[name.len() % 2]
}

#[durable]
async fn with_lazy_shop(name: String) -> u32 {
    lazy_price(&LAZY_SHOP, name).await
}

#[test]
fn lazy_static() {
    let mut future = Box::pin(with_lazy_shop("tea".to_owned()));
    assert!(poll_once(&mut future).is_pending());
    let snapshot = save(future.as_mut()).unwrap();
    assert_eq!(block_on(unsafe { restore_like(with_lazy_shop, &snapshot).unwrap() }), 2);
}

/// A value whose serialization fails or panics.
#[derive(Clone, Copy, Deserialize)]
struct Failing(u32);

impl Serialize for Failing {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            0 => Err(serde::ser::Error::custom("failed")),
            1 => panic!("failed"),
            _ => serializer.serialize_u32(self.0),
        }
    }
}

#[durable]
async fn fails(value: Failing) -> u32 {
    let mut before = 1;
    let r = &mut before;
    *r += 1;
    pause().await;
    *r += value.0;
    before
}

#[test]
fn usable_after_failed_save() {
    let mut future = Box::pin(fails(Failing(0)));
    assert!(poll_once(&mut future).is_pending());
    assert!(matches!(save(future.as_mut()), Err(Error::Value { .. })));
    assert_eq!(block_on(future), 2);

    let mut future = Box::pin(fails(Failing(1)));
    assert!(poll_once(&mut future).is_pending());
    let result =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| save(future.as_mut()).is_ok()));
    assert!(result.is_err());
    assert_eq!(block_on(future), 3);
}

/// The same function in several versions.
macro_rules! version {
    ($name:ident, |$pair:ident| $($body:tt)*) => {
        #[durable(name = "versioned")]
        async fn $name($pair: (String, String)) -> String {
            $($body)*
        }
    };
}

version! { v1, |pair| {
    let item = &pair.0;
    pause().await;
    item.clone()
}}
version! { same_target, |pair| {
    let item = &pair.0;
    let whole = &pair;
    pause().await;
    format!("{item} {}", whole.1)
}}
version! { other_target, |pair| {
    let item = &pair.1;
    pause().await;
    item.clone()
}}
version! { not_a_reference, |pair| {
    let item = pair.0.clone();
    pause().await;
    item + &pair.1
}}

fn changed<F: Future<Output = String> + Durable<Refs = Owned>>(
    like: impl Fn((String, String)) -> F,
) -> Result<String, Error> {
    let pair = ("a".to_owned(), "b".to_owned());
    let mut original = pin!(v1(pair));
    assert!(poll_once(&mut original).is_pending());
    let snapshot = save(original)?;
    unsafe { restore_compatible_like(like, &snapshot).map(block_on) }
}

#[test]
fn changed_functions() {
    assert_eq!(changed(v1).unwrap(), "a");
    assert_eq!(changed(same_target).unwrap(), "a b");
    let error = changed(other_target).unwrap_err();
    assert_eq!(error.to_string(), "`item` in `versioned` refers to `pair.1` now, not to `pair.0`",);
    let error = changed(not_a_reference).unwrap_err();
    assert!(matches!(error, Error::MissingValue { name, .. } if name == "item"));
}
