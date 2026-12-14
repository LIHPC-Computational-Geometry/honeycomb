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
fn read_and_write_atomic() {
    let var = TVar::new(42);
    assert_eq!(42, var.read_atomic());
    var.write_atomic(7);
    assert_eq!(7, var.read_atomic());

    let p = TI32::new(10);
    assert_eq!(10, p.read_atomic());
    p.write_atomic(-5);
    assert_eq!(-5, p.read_atomic());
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
    let mut tx = Transaction::new(&());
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
fn sserp_conflict_and_opacity_rules() {
    // Stale redundant read fails immediately.
    let var = TI32::new(0);
    let mut tx = Transaction::new(&());
    assert_eq!(tx.read(&var), Ok(0));
    atomically(&(), |other| var.write(other, 1));
    assert_eq!(tx.read(&var), Err(StmError::Failure));
    drop(tx);

    // Reading a write-locked variable fails immediately.
    let mut writer = Transaction::new(&());
    let mut reader = Transaction::new(&());
    writer.write(&var, 2).unwrap();
    assert_eq!(reader.read(&var), Err(StmError::Failure));

    // Write-write conflict fails immediately.
    let mut writer2 = Transaction::new(&());
    assert_eq!(writer2.write(&var, 3), Err(StmError::Failure));
    drop(writer);
    drop(reader);
    drop(writer2);

    // Read-only transaction commits in O(1) at its snapshot timestamp even if a
    // subsequent transaction updates the variable later.
    let mut ro = Transaction::new(&());
    assert_eq!(ro.read(&var), Ok(1));
    atomically(&(), |other| var.write(other, 99));
    assert!(ro.commit());
    assert_eq!(var.read_atomic(), 99);

    // Read-write transaction must validate its read set on commit (preventing write skew).
    let var2 = TI32::new(0);
    let mut stale_rw = Transaction::new(&());
    assert_eq!(stale_rw.read(&var), Ok(99));
    stale_rw.write(&var2, 7).unwrap();
    atomically(&(), |other| var.write(other, 100));
    assert!(!stale_rw.commit());
    assert_eq!(var.read_atomic(), 100);
    assert_eq!(var2.read_atomic(), 0);
}

#[test]
fn all_primitive_types_roundtrip() {
    macro_rules! check_primitive {
        ($ty:ident, $init:expr, $next:expr, $exch:expr) => {{
            let v = $ty::default();
            let v2 = v.clone();
            assert!($ty::ref_eq(&v, &v2));
            assert!(!$ty::ref_eq(&v, &$ty::new($init)));
            assert!(!format!("{v:?}").is_empty());

            v.write_atomic($init);
            assert_eq!(v.read_atomic(), $init);

            atomically(&(), |tx| v.write(tx, $next));
            assert_eq!(v.read_atomic(), $next);

            let prev = atomically(&(), |tx| v.exchange(tx, $exch));
            assert_eq!(prev, $next);
            assert_eq!(v.read_atomic(), $exch);

            atomically(&(), |tx| v.modify(tx, |_| $init));
            assert_eq!(v.read_atomic(), $init);
        }};
    }

    check_primitive!(TBool, false, true, false);
    check_primitive!(TI8, i8::MIN, -1, i8::MAX);
    check_primitive!(TU8, 0, 128, u8::MAX);
    check_primitive!(TI16, i16::MIN, -1234, i16::MAX);
    check_primitive!(TU16, 0, 42_000, u16::MAX);
    check_primitive!(TI32, i32::MIN, -987_654, i32::MAX);
    check_primitive!(TU32, 0, 3_000_000_000, u32::MAX);
    check_primitive!(TI64, i64::MIN, -1, i64::MAX);
    check_primitive!(TU64, 0, 0xDEAD_BEEF_CAFE_BABE, u64::MAX);
    check_primitive!(TIsize, isize::MIN, -42, isize::MAX);
    check_primitive!(TUsize, 0, 123_456, usize::MAX);
    check_primitive!(TChar, '\0', 'λ', '🦀');

    let f32_var = TF32::new(-0.0_f32);
    assert_eq!(f32_var.read_atomic().to_bits(), (-0.0_f32).to_bits());
    atomically(&(), |tx| f32_var.write(tx, f32::NAN));
    assert!(f32_var.read_atomic().is_nan());

    let f64_var = TF64::new(-0.0_f64);
    assert_eq!(f64_var.read_atomic().to_bits(), (-0.0_f64).to_bits());
    atomically(&(), |tx| f64_var.write(tx, std::f64::consts::PI));
    assert_eq!(
        f64_var.read_atomic().to_bits(),
        std::f64::consts::PI.to_bits()
    );

    let mut a = 11_u32;
    let mut b = 22_u32;
    let pa: *mut u32 = &raw mut a;
    let pb: *mut u32 = &raw mut b;
    let ptr_var: TPtr<u32> = TPtr::default();
    assert!(ptr_var.read_atomic().is_null());
    atomically(&(), |tx| ptr_var.write(tx, pa));
    assert_eq!(atomically(&(), |tx| ptr_var.exchange(tx, pb)), pa);
    let current_ptr = atomically(&(), |tx| ptr_var.read(tx));
    assert_eq!(current_ptr, pb);
    // SAFETY: `b` is alive and uniquely accessed here.
    assert_eq!(unsafe { *current_ptr }, 22);
}

#[test]
fn heterogeneous_primitive_and_generic_transaction() {
    let flag = TBool::new(false);
    let count = TUsize::new(10);
    let label = TVar::new(String::from("init"));

    let sum = atomically(&(), |tx| {
        let c = count.read(tx)?;
        let mut s = label.read(tx)?;
        s.push_str("-updated");
        count.write(tx, c + 5)?;
        flag.write(tx, true)?;
        label.write(tx, s)?;
        Ok(c + 5)
    });

    assert_eq!(sum, 15);
    assert!(flag.read_atomic());
    assert_eq!(count.read_atomic(), 15);
    assert_eq!(label.read_atomic(), "init-updated");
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
    let var = TI32::new(0);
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
    let var = TI32::new(0);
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
fn concurrent_increments_primitive_and_generic() {
    let prim = TUsize::new(0);
    let gen_var = TVar::new(0_usize);
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let p = prim.clone();
            let g = gen_var.clone();
            thread::spawn(move || {
                for _ in 0..200 {
                    atomically(&(), |tx| {
                        p.modify(tx, |x| x + 1)?;
                        g.modify(tx, |x| x + 1)
                    });
                }
            })
        })
        .collect();

    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(prim.read_atomic(), 800);
    assert_eq!(gen_var.read_atomic(), 800);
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

    let read = TI32::new(42);
    let x = Transaction::with_control(&(), |_| TransactionControl::Abort, |tx| read.read(tx));
    assert_eq!(x, TransactionResult::Validated(42));

    let y: TransactionResult<i32> =
        Transaction::with_control(&(), |_| TransactionControl::Abort, |_| Err(StmError::Retry));
    assert_eq!(y, TransactionResult::Abandoned);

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
fn panic_rolls_back_and_releases_write_locks() {
    let var = TI32::new(0);
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        atomically(&(), |tx| -> StmClosureResult<()> {
            var.write(tx, 99)?;
            panic!("boom");
        });
    }));
    assert!(res.is_err());
    assert_eq!(var.read_atomic(), 0);
    // Write lock must have been released so subsequent transactions succeed immediately.
    atomically(&(), |tx| var.write(tx, 5));
    assert_eq!(var.read_atomic(), 5);
}

#[test]
fn dropped_local_tvar_before_commit_is_safe() {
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

    let var = TI32::new(10);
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
    assert_eq!(tallies.n_read_after_write.load(Relaxed), 1);
    assert_eq!(tallies.n_write.load(Relaxed), 1);
}
