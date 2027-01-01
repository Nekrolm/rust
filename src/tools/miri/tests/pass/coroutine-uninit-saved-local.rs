//! A suspended coroutine can be moved even if one of its saved locals is not initialized.
#![feature(coroutines, coroutine_trait, stmt_expr_attributes)]

use std::hint::black_box;
use std::ops::{Coroutine, CoroutineState};
use std::pin::Pin;

fn main() {
    for init in [false, true] {
        let mut coroutine = #[coroutine]
        move || {
            let _uninit: String;
            let moved = String::from("moved");
            if init {
                _uninit = String::from("init");
                drop(black_box(moved));
            }
            yield;
        };
        assert!(matches!(Pin::new(&mut coroutine).resume(()), CoroutineState::Yielded(())));
        let mut coroutine = black_box(coroutine);
        assert!(matches!(Pin::new(&mut coroutine).resume(()), CoroutineState::Complete(())));
    }
}
