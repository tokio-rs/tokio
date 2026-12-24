#![cfg(feature = "macros")]
#![allow(clippy::disallowed_names)]

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use wasm_bindgen_test::wasm_bindgen_test as maybe_tokio_test;

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use tokio::test as maybe_tokio_test;

use tokio::sync::oneshot;
use tokio_test::{assert_ok, assert_pending, assert_ready};

use std::future::poll_fn;
use std::task::Poll::Ready;

#[maybe_tokio_test]
async fn sync_one_lit_expr_comma() {
    let foo = tokio::select! {
        foo = async { 1 } => foo,
    };

    assert_eq!(foo, 1);
}

#[maybe_tokio_test]
async fn no_branch_else_only() {
    let foo = tokio::select! {
        else => 1,
    };

    assert_eq!(foo, 1);
}

#[maybe_tokio_test]
async fn no_branch_else_only_biased() {
    let foo = tokio::select! {
        biased;
        else => 1,
    };

    assert_eq!(foo, 1);
}

#[maybe_tokio_test]
async fn nested_one() {
    let foo = tokio::select! {
        foo = async { 1 } => tokio::select! {
            bar = async { foo } => bar,
        },
    };

    assert_eq!(foo, 1);
}

#[maybe_tokio_test]
async fn sync_one_lit_expr_no_comma() {
    let foo = tokio::select! {
        foo = async { 1 } => foo
    };

    assert_eq!(foo, 1);
}

#[maybe_tokio_test]
async fn sync_one_lit_expr_block() {
    let foo = tokio::select! {
        foo = async { 1 } => { foo }
    };

    assert_eq!(foo, 1);
}

#[maybe_tokio_test]
async fn sync_one_await() {
    let foo = tokio::select! {
        foo = one() => foo,
    };

    assert_eq!(foo, 1);
}

#[maybe_tokio_test]
async fn sync_one_ident() {
    let one = one();

    let foo = tokio::select! {
        foo = one => foo,
    };

    assert_eq!(foo, 1);
}

#[maybe_tokio_test]
async fn sync_two() {
    use std::cell::Cell;

    let cnt = Cell::new(0);

    let res = tokio::select! {
        foo = async {
            cnt.set(cnt.get() + 1);
            1
        } => foo,
        bar = async {
            cnt.set(cnt.get() + 1);
            2
        } => bar,
    };

    assert_eq!(1, cnt.get());
    assert!(res == 1 || res == 2);
}

#[maybe_tokio_test]
async fn drop_in_fut() {
    let s = "hello".to_string();

    let res = tokio::select! {
        foo = async {
            let v = one().await;
            drop(s);
            v
        } => foo
    };

    assert_eq!(res, 1);
}

#[maybe_tokio_test]
#[cfg(feature = "full")]
async fn one_ready() {
    let (tx1, rx1) = oneshot::channel::<i32>();
    let (_tx2, rx2) = oneshot::channel::<i32>();

    tx1.send(1).unwrap();

    let v = tokio::select! {
        res = rx1 => {
            assert_ok!(res)
        },
        _ = rx2 => unreachable!(),
    };

    assert_eq!(1, v);
}

#[maybe_tokio_test]
#[cfg(feature = "full")]
async fn select_streams() {
    use tokio::sync::mpsc;

    let (tx1, mut rx1) = mpsc::unbounded_channel::<i32>();
    let (tx2, mut rx2) = mpsc::unbounded_channel::<i32>();

    tokio::spawn(async move {
        assert_ok!(tx2.send(1));
        tokio::task::yield_now().await;

        assert_ok!(tx1.send(2));
        tokio::task::yield_now().await;

        assert_ok!(tx2.send(3));
        tokio::task::yield_now().await;

        drop((tx1, tx2));
    });

    let mut rem = true;
    let mut msgs = vec![];

    while rem {
        tokio::select! {
            Some(x) = rx1.recv() => {
                msgs.push(x);
            }
            Some(y) = rx2.recv() => {
                msgs.push(y);
            }
            else => {
                rem = false;
            }
        }
    }

    msgs.sort_unstable();
    assert_eq!(&msgs[..], &[1, 2, 3]);
}

#[maybe_tokio_test]
async fn move_uncompleted_futures() {
    let (tx1, mut rx1) = oneshot::channel::<i32>();
    let (tx2, mut rx2) = oneshot::channel::<i32>();

    tx1.send(1).unwrap();
    tx2.send(2).unwrap();

    let ran;

    tokio::select! {
        res = &mut rx1 => {
            assert_eq!(1, assert_ok!(res));
            assert_eq!(2, assert_ok!(rx2.await));
            ran = true;
        },
        res = &mut rx2 => {
            assert_eq!(2, assert_ok!(res));
            assert_eq!(1, assert_ok!(rx1.await));
            ran = true;
        },
    }

    assert!(ran);
}

#[maybe_tokio_test]
async fn nested() {
    let res = tokio::select! {
        x = async { 1 } => {
            tokio::select! {
                y = async { 2 } => x + y,
            }
        }
    };

    assert_eq!(res, 3);
}

#[cfg(target_pointer_width = "64")]
mod pointer_64_tests {
    use super::maybe_tokio_test;
    use futures::future;

    #[maybe_tokio_test]
    async fn struct_size_1() {
        let fut = async {
            let ready = future::ready(0i32);

            tokio::select! {
                _ = ready => {},
            }
        };

        assert_eq!(size_of_val(&fut), 32);
    }

    #[maybe_tokio_test]
    async fn struct_size_2() {
        let fut = async {
            let ready1 = future::ready(0i32);
            let ready2 = future::ready(0i32);

            tokio::select! {
                _ = ready1 => {},
                _ = ready2 => {},
            }
        };

        assert_eq!(size_of_val(&fut), 40);
    }

    #[maybe_tokio_test]
    async fn struct_size_3() {
        let fut = async {
            let ready1 = future::ready(0i32);
            let ready2 = future::ready(0i32);
            let ready3 = future::ready(0i32);

            tokio::select! {
                _ = ready1 => {},
                _ = ready2 => {},
                _ = ready3 => {},
            }
        };

        assert_eq!(size_of_val(&fut), 48);
    }
}

#[maybe_tokio_test]
async fn mutable_borrowing_future_with_same_borrow_in_block() {
    let mut value = 234;

    tokio::select! {
        _ = require_mutable(&mut value) => { },
        _ = async_noop() => {
            value += 5;
        },
    }

    assert!(value >= 234);
}

#[maybe_tokio_test]
async fn mutable_borrowing_future_with_same_borrow_in_block_and_else() {
    let mut value = 234;

    tokio::select! {
        _ = require_mutable(&mut value) => { },
        _ = async_noop() => {
            value += 5;
        },
        else => {
            value += 27;
        },
    }

    assert!(value >= 234);
}

#[maybe_tokio_test]
async fn future_panics_after_poll() {
    use tokio_test::task;

    let (tx, rx) = oneshot::channel();

    let mut polled = false;

    let f = poll_fn(|_| {
        assert!(!polled);
        polled = true;
        Ready(None::<()>)
    });

    let mut f = task::spawn(async {
        tokio::select! {
            Some(_) = f => unreachable!(),
            ret = rx => ret.unwrap(),
        }
    });

    assert_pending!(f.poll());
    assert_pending!(f.poll());

    assert_ok!(tx.send(1));

    let res = assert_ready!(f.poll());
    assert_eq!(1, res);
}

#[maybe_tokio_test]
async fn disable_with_if() {
    use tokio_test::task;

    let f = poll_fn(|_| panic!());
    let (tx, rx) = oneshot::channel();

    let mut f = task::spawn(async {
        tokio::select! {
            _ = f, if false => unreachable!(),
            _ = rx => (),
        }
    });

    assert_pending!(f.poll());

    assert_ok!(tx.send(()));
    assert!(f.is_woken());

    assert_ready!(f.poll());
}

#[maybe_tokio_test]
async fn join_with_select() {
    use tokio_test::task;

    let (tx1, mut rx1) = oneshot::channel();
    let (tx2, mut rx2) = oneshot::channel();

    let mut f = task::spawn(async {
        let mut a = None;
        let mut b = None;

        while a.is_none() || b.is_none() {
            tokio::select! {
                v1 = &mut rx1, if a.is_none() => a = Some(assert_ok!(v1)),
                v2 = &mut rx2, if b.is_none() => b = Some(assert_ok!(v2))
            }
        }

        (a.unwrap(), b.unwrap())
    });

    assert_pending!(f.poll());

    assert_ok!(tx1.send(123));
    assert!(f.is_woken());
    assert_pending!(f.poll());

    assert_ok!(tx2.send(456));
    assert!(f.is_woken());
    let (a, b) = assert_ready!(f.poll());

    assert_eq!(a, 123);
    assert_eq!(b, 456);
}

#[tokio::test]
#[cfg(feature = "full")]
async fn use_future_in_if_condition() {
    use tokio::time::{self, Duration};

    tokio::select! {
        _ = time::sleep(Duration::from_millis(10)), if false => {
            panic!("if condition ignored")
        }
        _ = async { 1u32 } => {
        }
    }
}

#[tokio::test]
#[cfg(feature = "full")]
async fn use_future_in_if_condition_biased() {
    use tokio::time::{self, Duration};

    tokio::select! {
        biased;
        _ = time::sleep(Duration::from_millis(10)), if false => {
            panic!("if condition ignored")
        }
        _ = async { 1u32 } => {
        }
    }
}

#[maybe_tokio_test]
async fn many_branches() {
    let num = tokio::select! {
        #[cfg(any())]
        _ = async { 0 } => unreachable!(),
        x = async { 1 } => x,
        x = async { 1 } => x,
        #[cfg(any())]
        _ = async { 0 } => unreachable!(),
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        x = async { 1 } => x,
        #[cfg(any())]
        _ = async { 0 } => unreachable!(),
    };

    assert_eq!(1, num);
}

#[maybe_tokio_test]
async fn never_branch_no_warnings() {
    let t = tokio::select! {
        _ = async_never() => 0,
        one_async_ready = one() => one_async_ready,
    };
    assert_eq!(t, 1);
}

async fn one() -> usize {
    1
}

async fn require_mutable(_: &mut i32) {}
async fn async_noop() {}

async fn async_never() -> ! {
    futures::future::pending().await
}

// From https://github.com/tokio-rs/tokio/issues/2857
#[maybe_tokio_test]
async fn mut_on_left_hand_side() {
    let v = async move {
        let ok = async { 1 };
        tokio::pin!(ok);
        tokio::select! {
            mut a = &mut ok => {
                a += 1;
                a
            }
        }
    }
    .await;
    assert_eq!(v, 2);
}

#[maybe_tokio_test]
async fn biased_one_not_ready() {
    let (_tx1, rx1) = oneshot::channel::<i32>();
    let (tx2, rx2) = oneshot::channel::<i32>();
    let (tx3, rx3) = oneshot::channel::<i32>();

    tx2.send(2).unwrap();
    tx3.send(3).unwrap();

    let v = tokio::select! {
        biased;

        _ = rx1 => unreachable!(),
        res = rx2 => {
            assert_ok!(res)
        },
        _ = rx3 => {
            panic!("This branch should never be activated because `rx2` should be polled before `rx3` due to `biased;`.")
        }
    };

    assert_eq!(2, v);
}

#[maybe_tokio_test]
#[cfg(feature = "full")]
async fn biased_eventually_ready() {
    use tokio::task::yield_now;

    let one = async {};
    let two = async { yield_now().await };
    let three = async { yield_now().await };

    let mut count = 0u8;

    tokio::pin!(one, two, three);

    loop {
        tokio::select! {
            biased;

            _ = &mut two, if count < 2 => {
                count += 1;
                assert_eq!(count, 2);
            }
            _ = &mut three, if count < 3 => {
                count += 1;
                assert_eq!(count, 3);
            }
            _ = &mut one, if count < 1 => {
                count += 1;
                assert_eq!(count, 1);
            }
            else => break,
        }
    }

    assert_eq!(count, 3);
}

// https://github.com/tokio-rs/tokio/issues/3830
// https://github.com/rust-lang/rust-clippy/issues/7304
#[warn(clippy::default_numeric_fallback)]
pub async fn default_numeric_fallback() {
    tokio::select! {
        _ = async {} => (),
        else => (),
    }
}

// https://github.com/tokio-rs/tokio/issues/4182
#[maybe_tokio_test]
async fn mut_ref_patterns() {
    tokio::select! {
        Some(mut foo) = async { Some("1".to_string()) } => {
            assert_eq!(foo, "1");
            foo = "2".to_string();
            assert_eq!(foo, "2");
        },
    };

    tokio::select! {
        Some(ref foo) = async { Some("1".to_string()) } => {
            assert_eq!(*foo, "1");
        },
    };

    tokio::select! {
        Some(ref mut foo) = async { Some("1".to_string()) } => {
            assert_eq!(*foo, "1");
            *foo = "2".to_string();
            assert_eq!(*foo, "2");
        },
    };

    tokio::select! {
        #[cfg(all())]
        Some(ref mut foo) = async { Some("1".to_string()) } => {
            assert_eq!(*foo, "1");
            *foo = "2".to_string();
            assert_eq!(*foo, "2");
        },
    };
}

#[maybe_tokio_test]
async fn cfg_disabled_branch_forms_do_not_resolve() {
    let non_terminal = tokio::select! {
        // Block handler, condition, trailing comma.
        #[cfg(any())]
        missing::Pattern(binding) = missing::future::<missing::Type>(missing_variable),
            if missing::precondition() => { missing::handler(binding) },

        // Block handler, trailing comma.
        #[cfg(any())]
        missing::Pattern(binding) = missing::future::<missing::Type>(missing_variable) => {
            missing::handler(binding)
        },

        // Block handler, condition, no trailing comma.
        #[cfg(any())]
        missing::Pattern(binding) = missing::future::<missing::Type>(missing_variable),
            if missing::precondition() => { missing::handler(binding) }

        // Block handler, no trailing comma.
        #[cfg(any())]
        missing::Pattern(binding) = missing::future::<missing::Type>(missing_variable) => {
            missing::handler(binding)
        }

        // Expression handler, condition, trailing comma.
        #[cfg(any())]
        missing::Pattern(binding) = missing::future::<missing::Type>(missing_variable),
            if missing::precondition() => missing::handler(binding),

        // Expression handler, trailing comma.
        #[cfg(any())]
        missing::Pattern(binding) = missing::future::<missing::Type>(missing_variable) =>
            missing::handler(binding),

        else => 1usize,
    };

    let expression_condition_terminal = tokio::select! {
        value = async { 2usize } => value,
        #[cfg(any())]
        missing::Pattern(binding) = missing::future::<missing::Type>(missing_variable),
            if missing::precondition() => missing::handler(binding)
    };

    let expression_terminal = tokio::select! {
        value = async { 3usize } => value,
        #[cfg(any())]
        missing::Pattern(binding) = missing::future::<missing::Type>(missing_variable) =>
            missing::handler(binding)
    };

    assert_eq!(
        [
            non_terminal,
            expression_condition_terminal,
            expression_terminal,
        ],
        [1, 2, 3]
    );
}

#[maybe_tokio_test]
async fn cfg_branches_before_between_and_after_enabled_branches() {
    let value = tokio::select! {
        biased;

        #[cfg(any())]
        _ = async { 0usize } => 0,
        _ = std::future::pending::<usize>(), if false => 1,
        #[cfg(any())]
        _ = async { 0usize } => 0,
        value = async { 2usize } => value,
        #[cfg(any())]
        _ = async { 0usize } => 0,
    };

    assert_eq!(value, 2);
}

#[maybe_tokio_test]
async fn cfg_compound_predicates_and_survivor_orders() {
    let included = tokio::select! {
        #[cfg(all(all(), not(any())))]
        value = async { String::from("included") } => value,
        _ = std::future::pending::<String>() => unreachable!(),
    };

    let excluded = tokio::select! {
        value = async { String::from("ordinary") } => value,
        #[cfg(any(any(), not(all())))]
        _ = async { String::from("excluded") } => unreachable!(),
    };

    assert_eq!(included, "included");
    assert_eq!(excluded, "ordinary");
}

#[maybe_tokio_test]
async fn cfg_true_branch_preserves_precondition_semantics() {
    use std::cell::Cell;

    let constructions = Cell::new(0);
    let value = tokio::select! {
        #[cfg(all())]
        _ = {
            constructions.set(constructions.get() + 1);
            std::future::pending::<()>()
        }, if false => 0,
        else => 1,
    };

    assert_eq!(value, 1);
    assert_eq!(constructions.get(), 1);
}

#[maybe_tokio_test]
async fn cfg_all_disabled_uses_else() {
    let unbiased = tokio::select! {
        #[cfg(any())]
        missing::Pattern(value) = missing::future::<missing::Type>(missing_variable),
            if missing::precondition() => missing::handler(value),
        else => 11usize,
    };

    let biased = tokio::select! {
        biased;

        #[cfg(any())]
        missing::Pattern(value) = missing::future::<missing::Type>(missing_variable),
            if missing::precondition() => missing::handler(value),
        else => 12usize,
    };

    assert_eq!(unbiased, 11);
    assert_eq!(biased, 12);
}

#[cfg(panic = "unwind")]
#[cfg(not(target_family = "wasm"))] // wasm currently doesn't support unwinding
#[maybe_tokio_test]
async fn cfg_all_disabled_without_else_panics() {
    use futures::FutureExt;

    let panic = std::panic::AssertUnwindSafe(async {
        tokio::select! {
            #[cfg(any())]
            missing::Pattern(value) = missing::future::<missing::Type>(missing_variable),
                if missing::precondition() => missing::handler(value),
        }
    })
    .catch_unwind()
    .await
    .expect_err("select! should panic when cfg excludes every branch");

    let message = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str));
    assert_eq!(
        message,
        Some("all branches are disabled and there is no else branch")
    );
}

#[maybe_tokio_test]
async fn cfg_biased_first_branch_disabled() {
    let value = tokio::select! {
        biased;

        #[cfg(any())]
        _ = async { 0usize } => 0,
        value = async { 1usize } => value,
        _ = async { 2usize } => 2,
    };

    assert_eq!(value, 1);
}

#[maybe_tokio_test]
async fn cfg_preserves_all_branch_grammar_forms() {
    let block_condition_comma = tokio::select! {
        #[cfg(all())]
        value = async { 1usize }, if true => { value },
        _ = std::future::pending::<usize>() => unreachable!(),
    };

    let block_comma = tokio::select! {
        #[cfg(all())]
        value = async { 2usize } => { value },
        _ = std::future::pending::<usize>() => unreachable!(),
    };

    let block_condition_no_comma = tokio::select! {
        #[cfg(all())]
        value = async { 3usize }, if true => { value }
        _ = std::future::pending::<usize>() => unreachable!(),
    };

    let block_no_comma = tokio::select! {
        #[cfg(all())]
        value = async { 4usize } => { value }
        _ = std::future::pending::<usize>() => unreachable!(),
    };

    let expression_condition_terminal = tokio::select! {
        #[cfg(all())]
        value = async { 5usize }, if true => value
    };

    let expression_terminal = tokio::select! {
        #[cfg(all())]
        value = async { 6usize } => value
    };

    let expression_condition_comma = tokio::select! {
        #[cfg(all())]
        value = async { 7usize }, if true => match value {
            7 => value,
            _ => unreachable!(),
        },
        _ = std::future::pending::<usize>() => unreachable!(),
    };

    let expression_comma = tokio::select! {
        #[cfg(all())]
        value = async { 8usize } => match value {
            8 => value,
            _ => unreachable!(),
        },
        _ = std::future::pending::<usize>() => unreachable!(),
    };

    assert_eq!(
        [
            block_condition_comma,
            block_comma,
            block_condition_no_comma,
            block_no_comma,
            expression_condition_terminal,
            expression_terminal,
            expression_condition_comma,
            expression_comma,
        ],
        [1, 2, 3, 4, 5, 6, 7, 8]
    );
}

#[maybe_tokio_test]
async fn cfg_nested_selects() {
    let value = tokio::select! {
        #[cfg(all())]
        outer = async { 2usize } => tokio::select! {
            #[cfg(any())]
            _ = async { 0usize } => 0,
            #[cfg(all())]
            inner = async { 3usize } => outer + inner,
        },
    };

    assert_eq!(value, 5);
}

#[test]
fn cfg_disabled_branch_has_no_future_or_output_storage() {
    let baseline = async {
        tokio::select! {
            value = std::future::pending::<usize>() => value,
        }
    };

    let with_disabled = async {
        tokio::select! {
            #[cfg(any())]
            value = async { [0u8; 4096] } => value.len(),
            value = std::future::pending::<usize>() => value,
        }
    };

    assert_eq!(size_of_val(&with_disabled), size_of_val(&baseline));
}

#[maybe_tokio_test]
async fn cfg_heavy_branch_list() {
    let value = tokio::select! {
        biased;

        #[cfg(any())]
        _ = async { 0usize } => 0,
        #[cfg(any())]
        _ = async { 1usize } => 1,
        #[cfg(any())]
        _ = async { 2usize } => 2,
        #[cfg(any())]
        _ = async { 3usize } => 3,
        #[cfg(any())]
        _ = async { 4usize } => 4,
        #[cfg(any())]
        _ = async { 5usize } => 5,
        #[cfg(any())]
        _ = async { 6usize } => 6,
        #[cfg(any())]
        _ = async { 7usize } => 7,
        #[cfg(any())]
        _ = async { 8usize } => 8,
        #[cfg(any())]
        _ = async { 9usize } => 9,
        #[cfg(any())]
        _ = async { 10usize } => 10,
        #[cfg(any())]
        _ = async { 11usize } => 11,
        #[cfg(any())]
        _ = async { 12usize } => 12,
        #[cfg(any())]
        _ = async { 13usize } => 13,
        #[cfg(any())]
        _ = async { 14usize } => 14,
        #[cfg(any())]
        _ = async { 15usize } => 15,
        #[cfg(all())]
        value = async { 16usize } => value,
    };

    assert_eq!(value, 16);
}

#[cfg(tokio_unstable)]
mod unstable {
    use tokio::runtime::RngSeed;

    #[test]
    fn deterministic_select_current_thread() {
        let seed = b"bytes used to generate seed";
        let rt1 = tokio::runtime::Builder::new_current_thread()
            .rng_seed(RngSeed::from_bytes(seed))
            .build()
            .unwrap();
        let rt1_values = rt1.block_on(async { (select_0_to_9().await, select_0_to_9().await) });

        let rt2 = tokio::runtime::Builder::new_current_thread()
            .rng_seed(RngSeed::from_bytes(seed))
            .build()
            .unwrap();
        let rt2_values = rt2.block_on(async { (select_0_to_9().await, select_0_to_9().await) });

        assert_eq!(rt1_values, rt2_values);
    }

    #[test]
    fn cfg_disabled_branches_do_not_change_randomized_selection() {
        let seed = b"cfg-disabled branches do not affect branch count";
        let plain = tokio::runtime::Builder::new_current_thread()
            .rng_seed(RngSeed::from_bytes(seed))
            .build()
            .unwrap()
            .block_on(async { collect_plain_sequence().await });
        let with_disabled = tokio::runtime::Builder::new_current_thread()
            .rng_seed(RngSeed::from_bytes(seed))
            .build()
            .unwrap()
            .block_on(async { collect_cfg_sequence().await });

        assert_eq!(plain, with_disabled);
    }

    #[test]
    #[cfg(all(feature = "rt-multi-thread", not(target_os = "wasi")))]
    fn deterministic_select_multi_thread() {
        let seed = b"bytes used to generate seed";
        let (tx, rx) = std::sync::mpsc::channel();
        let rt1 = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .on_thread_park(move || tx.send(()).unwrap())
            .rng_seed(RngSeed::from_bytes(seed))
            .build()
            .unwrap();

        // This makes sure that `enter_runtime()` from worker thread is called before the one from main thread,
        // ensuring that the RNG state is consistent. See also https://github.com/tokio-rs/tokio/pull/7495.
        rx.recv().unwrap();

        let rt1_values = rt1.block_on(async {
            tokio::spawn(async { (select_0_to_9().await, select_0_to_9().await) })
                .await
                .unwrap()
        });

        let (tx, rx) = std::sync::mpsc::channel();
        let rt2 = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .on_thread_park(move || tx.send(()).unwrap())
            .rng_seed(RngSeed::from_bytes(seed))
            .build()
            .unwrap();

        // This makes sure that `enter_runtime()` from worker thread is called before the one from main thread,
        // ensuring that the RNG state is consistent. See also https://github.com/tokio-rs/tokio/pull/7495.
        rx.recv().unwrap();

        let rt2_values = rt2.block_on(async {
            tokio::spawn(async { (select_0_to_9().await, select_0_to_9().await) })
                .await
                .unwrap()
        });

        assert_eq!(rt1_values, rt2_values);
    }

    async fn select_0_to_9() -> u32 {
        tokio::select!(
            x = async { 0 } => x,
            x = async { 1 } => x,
            x = async { 2 } => x,
            x = async { 3 } => x,
            x = async { 4 } => x,
            x = async { 5 } => x,
            x = async { 6 } => x,
            x = async { 7 } => x,
            x = async { 8 } => x,
            x = async { 9 } => x,
        )
    }

    async fn collect_plain_sequence() -> Vec<u8> {
        let mut values = Vec::with_capacity(256);
        for _ in 0..256 {
            values.push(tokio::select! {
                value = async { 0u8 } => value,
                value = async { 1u8 } => value,
                value = async { 2u8 } => value,
            });
        }
        values
    }

    async fn collect_cfg_sequence() -> Vec<u8> {
        let mut values = Vec::with_capacity(256);
        for _ in 0..256 {
            values.push(tokio::select! {
                #[cfg(any())]
                _ = async { 10u8 } => 10,
                value = async { 0u8 } => value,
                #[cfg(any())]
                _ = async { 11u8 } => 11,
                value = async { 1u8 } => value,
                value = async { 2u8 } => value,
                #[cfg(any())]
                _ = async { 12u8 } => 12,
            });
        }
        values
    }
}

#[tokio::test]
async fn select_into_future() {
    struct NotAFuture;
    impl std::future::IntoFuture for NotAFuture {
        type Output = ();
        type IntoFuture = std::future::Ready<()>;

        fn into_future(self) -> Self::IntoFuture {
            std::future::ready(())
        }
    }

    tokio::select! {
        () = NotAFuture => {},
    }

    tokio::select! {
        #[cfg(all())]
        () = NotAFuture => {},
    }
}

// regression test for https://github.com/tokio-rs/tokio/issues/6721
#[tokio::test]
async fn temporary_lifetime_extension() {
    tokio::select! {
        () = &mut std::future::ready(()) => {},
    }

    tokio::select! {
        #[cfg(all())]
        () = &mut std::future::ready(()) => {},
    }
}

#[tokio::test]
async fn select_is_budget_aware() {
    const BUDGET: usize = 128;

    let task = || {
        Box::pin(async move {
            tokio::select! {
                biased;

                () = tokio::task::coop::consume_budget() => {},
                () = std::future::ready(()) => {}
            }
        })
    };

    for _ in 0..BUDGET {
        let poll = futures::poll!(&mut task());
        assert!(poll.is_ready());
    }

    let poll = futures::poll!(&mut task());
    assert!(poll.is_pending());
}

#[maybe_tokio_test]
#[deny(clippy::redundant_pub_crate)]
async fn clippy_redundant_pub_crate() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(1);
    drop(tx);

    tokio::select! {
        Some(()) = rx.recv() => {}
        else => {}
    }
}

// The constant declared by the macro must not shadow a constant of the caller.
#[maybe_tokio_test]
async fn caller_names_const_branches() {
    const BRANCHES: u32 = 100;

    let res = tokio::select! {
        Some(BRANCHES) = async { Some(BRANCHES) }, if BRANCHES == 100 => BRANCHES,
        else => 0,
    };

    assert_eq!(res, 100);
}

#[maybe_tokio_test]
async fn caller_names_type_pin() {
    #[derive(Debug, PartialEq)]
    struct Pin(u32);

    let res = tokio::select! {
        Pin(x) = async { Pin(100) }, if Pin(1) == Pin(1) => Pin(x),
        else => Pin(0),
    };

    assert_eq!(res, Pin(100));
}
