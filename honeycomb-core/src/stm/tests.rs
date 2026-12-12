use std::sync::mpsc::channel;
use std::thread;
use std::time::Duration;

use super::*;

fn async_test<T, F, G>(wait_ms: u64, f: F, g: G) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
    G: FnOnce(),
{
    let (tx, rx) = channel();
    thread::spawn(move || {
        let _ = tx.send(f());
    });
    g();
    rx.recv_timeout(Duration::from_millis(wait_ms)).ok()
}

#[test]
fn read_atomic() {
    let var = TVar::new(42);
    assert_eq!(42, var.read_atomic());
}

#[test]
fn write_atomic() {
    let var = TVar::new(42);
    var.write_atomic(7);
    assert_eq!(7, var.read_atomic());
}

#[test]
fn ref_eq_and_debug() {
    let a = TVar::new(10);
    let b = a.clone();
    let c = TVar::new(10);
    assert!(TVar::ref_eq(&a, &b));
    assert!(!TVar::ref_eq(&a, &c));
    assert_eq!(format!("{a:?}"), "TVar { value: 10 }");
}

#[test]
fn read_and_write_log() {
    let mut tx = Transaction::default();
    let var = TVar::new(vec![1, 2]);
    assert_eq!(tx.read(&var).unwrap(), vec![1, 2]);

    tx.write(&var, vec![1, 2, 3, 4]).unwrap();
    assert_eq!(tx.read(&var).unwrap(), vec![1, 2, 3, 4]);
    // Uncommitted write does not mutate underlying variable.
    assert_eq!(var.read_atomic(), vec![1, 2]);
    assert!(tx.commit());
    assert_eq!(var.read_atomic(), vec![1, 2, 3, 4]);
}

#[test]
fn stm_nested_read_after_write() {
    let var = TVar::new(0);

    let x = atomically(&(), |tx| {
        var.write(tx, 42)?;
        var.read(tx)
    });

    assert_eq!(42, x);
}

#[test]
fn modify_and_exchange() {
    let var = TVar::new(21);
    atomically(&(), |tx| var.modify(tx, |x| x * 2));
    assert_eq!(var.read_atomic(), 42);

    let prev = atomically(&(), |tx| var.exchange(tx, 7));
    assert_eq!(prev, 42);
    assert_eq!(var.read_atomic(), 7);
}

#[test]
fn modify_and_exchange_after_read_and_write() {
    let var = TVar::new(1);
    let old = atomically(&(), |tx| {
        let a = var.read(tx)?;
        assert_eq!(a, 1);
        var.modify(tx, |v| v + 4)?;
        let prev = var.exchange(tx, 10)?;
        assert_eq!(prev, 5);
        var.write(tx, 20)?;
        var.exchange(tx, 30)
    });
    assert_eq!(old, 20);
    assert_eq!(var.read_atomic(), 30);
}

#[test]
fn threaded_retry_spins_until_updated() {
    let var = TVar::new(0);
    let varc = var.clone();

    let x = async_test(
        1000,
        move || {
            atomically(&(), |tx| {
                let x = varc.read(tx)?;
                if x == 0 {
                    thread::yield_now();
                    retry()
                } else {
                    Ok(x)
                }
            })
        },
        || {
            thread::sleep(Duration::from_millis(50));
            atomically(&(), |tx| var.write(tx, 42));
        },
    )
    .unwrap();

    assert_eq!(42, x);
}

#[test]
fn read_write_interfere() {
    let var = TVar::new(0);
    let varc = var.clone();

    let t = thread::spawn(move || {
        atomically(&(), |tx| {
            let x = varc.read(tx)?;
            thread::sleep(Duration::from_millis(150));
            varc.write(tx, x + 10)
        });
    });

    thread::sleep(Duration::from_millis(50));
    atomically(&(), |tx| var.write(tx, 32));

    t.join().unwrap();
    assert_eq!(42, var.read_atomic());
}

#[test]
fn concurrent_increments() {
    let var = TVar::new(0_usize);
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let v = var.clone();
            thread::spawn(move || {
                for _ in 0..200 {
                    atomically(&(), |tx| v.modify(tx, |x| x + 1));
                }
            })
        })
        .collect();

    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(var.read_atomic(), 800);
}

#[test]
fn unwrap_and_guard_helpers() {
    #[derive(Debug, Eq, PartialEq)]
    struct ErrVal;

    assert_eq!(atomically(&(), |_| unwrap_or_retry(Some(42))), 42);
    assert_eq!(unwrap_or_retry::<i32>(None), retry());
    assert_eq!(guard(true), Ok(()));
    assert_eq!(guard(false), retry());

    assert_eq!(
        atomically_with_err(&(), |_| unwrap_or_abort(Some(7), ErrVal)),
        Ok(7)
    );
    assert_eq!(
        atomically_with_err(&(), |_| unwrap_or_abort::<i32, _>(None, ErrVal)),
        Err(ErrVal)
    );
}

#[test]
fn abort_and_with_control() {
    #[derive(Debug, Eq, PartialEq)]
    struct MyError;

    let res: Result<u32, _> = atomically_with_err(&(), |_| abort(MyError));
    assert_eq!(res, Err(MyError));

    let read = TVar::new(42);
    let x = Transaction::with_control(&(), |_| TransactionControl::Abort, |tx| read.read(tx));
    assert_eq!(x, Some(42));

    let y: Option<i32> =
        Transaction::with_control(&(), |_| TransactionControl::Abort, |_| Err(StmError::Retry));
    assert_eq!(y, None);

    let z: TransactionResult<i32, MyError> = Transaction::with_control_and_err(
        &(),
        |_| TransactionControl::Abort,
        |_| Err(TransactionError::Stm(StmError::Retry)),
    );
    assert!(z.failed());

    let cancelled: TransactionResult<i32, MyError> =
        Transaction::with_control_and_err(&(), |_| TransactionControl::Retry, |_| abort(MyError));
    assert_eq!(cancelled.cancelled(), Some(MyError));
}

#[test]
#[should_panic(expected = "STM: Nested Transaction")]
fn nested_transaction_panics() {
    Transaction::with(&(), |_| {
        Transaction::with(&(), |_| Ok(42));
        Ok(1)
    });
}

#[test]
fn panic_resets_guard_and_does_not_commit() {
    let var = TVar::new(0);
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        atomically(&(), |tx| -> StmClosureResult<()> {
            var.write(tx, 99)?;
            panic!("boom");
        });
    }));
    assert!(res.is_err());
    assert_eq!(var.read_atomic(), 0);
    // Subsequent transactions on the same thread must still work.
    assert_eq!(atomically(&(), |tx| var.read(tx)), 0);
}

#[test]
fn dropped_local_tvar_before_commit_is_safe() {
    // Regression test: dropping a TVar created inside a transaction before commit
    // must keep its VarControlBlock alive in the transaction register.
    let result = atomically(&(), |tx| {
        let ephemeral = TVar::new(123);
        let val = ephemeral.read(tx)?;
        ephemeral.write(tx, val + 1)?;
        drop(ephemeral);
        Ok(val)
    });
    assert_eq!(result, 123);
}

#[cfg(feature = "profiling")]
#[test]
fn profiling_tallies() {
    use std::sync::atomic::Ordering::Relaxed;

    let var = TVar::new(10);
    let (val, tallies) = profile_atomically(&(), |tx| {
        let a = var.read(tx)?;
        let b = var.read(tx)?;
        var.write(tx, a + b)?;
        var.read(tx)
    });
    assert_eq!(val, 20);
    assert_eq!(tallies.n_attempts.load(Relaxed), 1);
    assert_eq!(tallies.n_read.load(Relaxed), 3);
    assert_eq!(tallies.n_redundant_read.load(Relaxed), 1);
    assert_eq!(tallies.n_write.load(Relaxed), 1);
}
