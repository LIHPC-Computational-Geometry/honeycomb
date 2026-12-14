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

#[test]
fn retry_resets_transaction_clock() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let a = TU64::new(0);
    let b = TU64::new(0);
    // Bump `a`'s version timestamp far ahead of `b`.
    for i in 1..=10 {
        atomically(&(), |tx| a.write(tx, i));
    }

    let attempts = AtomicUsize::new(0);
    let val = atomically(&(), |tx| {
        let attempt = attempts.fetch_add(1, Ordering::Relaxed);
        if attempt == 0 {
            let _ = a.read(tx)?;
            return retry();
        }
        // On retry, `clock` must have been reset to 0; reading `b` (ts=0) and writing
        // `b` must commit cleanly with timestamp 1.
        let cur = b.read(tx)?;
        b.write(tx, cur + 42)?;
        Ok(cur + 42)
    });
    assert_eq!(val, 42);
    assert_eq!(attempts.load(Ordering::Relaxed), 2);
    assert_eq!(b.read_atomic(), 42);
}

#[test]
fn read_then_write_detects_concurrent_update() {
    let x = TI32::new(1);
    let mut tx = Transaction::new(&());
    assert_eq!(tx.read(&x), Ok(1));

    // Concurrent commit bumps `x`'s timestamp.
    atomically(&(), |other| x.write(other, 2));

    // Both `write` and `exchange` must detect the stale read and release the lock.
    assert_eq!(tx.write(&x, 3), Err(StmError::Failure));
    assert_eq!(tx.exchange(&x, 4), Err(StmError::Failure));
    drop(tx);

    // Lock must be released cleanly so subsequent transactions succeed.
    assert_eq!(atomically(&(), |other| x.read(other)), 2);
}

#[test]
fn concurrent_bank_transfers_stress() {
    const N_ACCOUNTS: usize = 8;
    const INIT_BALANCE: u64 = 1_000;
    const N_THREADS: usize = 8;
    const N_TRANSFERS: usize = 2_000;

    let accounts: Vec<TU64> = (0..N_ACCOUNTS).map(|_| TU64::new(INIT_BALANCE)).collect();
    let threads: Vec<_> = (0..N_THREADS)
        .map(|tid| {
            let accs = accounts.clone();
            thread::spawn(move || {
                let mut state = (tid as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                for _ in 0..N_TRANSFERS {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    let from = (state as usize) % N_ACCOUNTS;
                    let to = ((state >> 8) as usize) % N_ACCOUNTS;
                    if from == to {
                        continue;
                    }
                    let amount = ((state >> 16) % 50) + 1;
                    atomically(&(), |tx| {
                        let src = accs[from].read(tx)?;
                        if src < amount {
                            return Ok(());
                        }
                        let dst = accs[to].read(tx)?;
                        accs[from].write(tx, src - amount)?;
                        accs[to].write(tx, dst + amount)?;
                        Ok(())
                    });
                }
            })
        })
        .collect();

    for t in threads {
        t.join().unwrap();
    }

    let total: u64 = accounts.iter().map(TU64::read_atomic).sum();
    assert_eq!(total, (N_ACCOUNTS as u64) * INIT_BALANCE);
}

#[test]
fn concurrent_cmap2_betas_vertices_and_attributes_stress() {
    use std::sync::Arc;

    use crate::attributes::{AttrSparseVec, AttributeBind, AttributeError, AttributeUpdate};
    use crate::cmap::{CMap2, CMapBuilder, OrbitPolicy, VertexIdType};
    use crate::geometry::Vertex2;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct WeightA(u64);
    impl AttributeUpdate for WeightA {
        fn merge(a: Self, b: Self) -> Result<Self, AttributeError> {
            Ok(Self(a.0 + b.0))
        }
        fn split(a: Self) -> Result<(Self, Self), AttributeError> {
            Ok((Self(a.0 / 2), Self(a.0 - a.0 / 2)))
        }
    }
    impl AttributeBind for WeightA {
        type StorageType = AttrSparseVec<Self>;
        type IdentifierType = VertexIdType;
        const BIND_POLICY: OrbitPolicy = OrbitPolicy::Vertex;
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct TagB(u32);
    impl AttributeUpdate for TagB {
        fn merge(a: Self, b: Self) -> Result<Self, AttributeError> {
            Ok(Self(a.0.wrapping_add(b.0)))
        }
        fn split(a: Self) -> Result<(Self, Self), AttributeError> {
            Ok((a, a))
        }
    }
    impl AttributeBind for TagB {
        type StorageType = AttrSparseVec<Self>;
        type IdentifierType = VertexIdType;
        const BIND_POLICY: OrbitPolicy = OrbitPolicy::Vertex;
    }

    const N_VERTS: usize = 8;
    const INIT_W: u64 = 1_000;

    let map: CMap2<f64> = CMapBuilder::<2>::from_n_darts(N_VERTS)
        .add_attribute::<WeightA>()
        .add_attribute::<TagB>()
        .build()
        .unwrap();

    for i in 1..=(N_VERTS as u32) {
        map.write_vertex(i, Vertex2(f64::from(i), 0.0));
        map.write_attribute::<WeightA>(i, WeightA(INIT_W));
        map.write_attribute::<TagB>(i, TagB(i));
    }

    let map = Arc::new(map);
    let threads: Vec<_> = (0..4)
        .map(|tid| {
            let map = Arc::clone(&map);
            thread::spawn(move || {
                let mut state = (tid as u64 + 7).wrapping_mul(0x517C_C1B7_2722_0A95);
                for _ in 0..500 {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    let a = ((state as usize) % N_VERTS) as u32 + 1;
                    let b = (((state >> 8) as usize) % N_VERTS) as u32 + 1;
                    if a == b {
                        continue;
                    }
                    let delta = ((state >> 16) % 25) + 1;
                    atomically(&*map, |tx| {
                        let wa = map.read_attribute_tx::<WeightA>(tx, a)?.unwrap();
                        let wb = map.read_attribute_tx::<WeightA>(tx, b)?.unwrap();
                        if wa.0 < delta {
                            return Ok(());
                        }
                        let va = map.read_vertex_tx(tx, a)?.unwrap();
                        let vb = map.read_vertex_tx(tx, b)?.unwrap();
                        let ta = map.read_attribute_tx::<TagB>(tx, a)?.unwrap();
                        let tb = map.read_attribute_tx::<TagB>(tx, b)?.unwrap();

                        map.write_attribute_tx::<WeightA>(tx, a, WeightA(wa.0 - delta))?;
                        map.write_attribute_tx::<WeightA>(tx, b, WeightA(wb.0 + delta))?;
                        map.write_attribute_tx::<TagB>(tx, a, tb)?;
                        map.write_attribute_tx::<TagB>(tx, b, ta)?;
                        map.write_vertex_tx(tx, a, Vertex2(va.0, va.1 + 1.0))?;
                        map.write_vertex_tx(tx, b, Vertex2(vb.0, vb.1 - 1.0))?;
                        Ok(())
                    });
                }
            })
        })
        .collect();

    for t in threads {
        t.join().unwrap();
    }

    let total_w: u64 = (1..=(N_VERTS as u32))
        .map(|i| map.read_attribute::<WeightA>(i).unwrap().0)
        .sum();
    let total_y: f64 = (1..=(N_VERTS as u32))
        .map(|i| map.read_vertex(i).unwrap().1)
        .sum();
    let total_tags: u32 = (1..=(N_VERTS as u32))
        .map(|i| map.read_attribute::<TagB>(i).unwrap().0)
        .sum();
    let expected_tags: u32 = (1..=(N_VERTS as u32)).sum();

    assert_eq!(total_w, (N_VERTS as u64) * INIT_W);
    assert!(total_y.abs() < 1e-9);
    assert_eq!(total_tags, expected_tags);
}

#[test]
fn tls_transaction_recovers_after_panic_on_map() {
    use crate::cmap::{CMap2, CMapBuilder};
    use crate::geometry::Vertex2;

    let map1: CMap2<f64> = CMapBuilder::<2>::from_n_darts(2).build().unwrap();
    map1.write_vertex(1, Vertex2(1.0, 2.0));

    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        atomically(&map1, |tx| -> StmClosureResult<()> {
            map1.write_vertex_tx(tx, 1, Vertex2(9.0, 9.0))?;
            panic!("intentional unwind");
        });
    }));
    assert!(panicked.is_err());
    // Lock must be released and original vertex preserved.
    assert_eq!(map1.read_vertex(1), Some(Vertex2(1.0, 2.0)));

    // Thread-local Transaction must cleanly rebind to a second map after unwind.
    let map2: CMap2<f64> = CMapBuilder::<2>::from_n_darts(2).build().unwrap();
    atomically(&map2, |tx| map2.write_vertex_tx(tx, 1, Vertex2(3.0, 4.0)));
    assert_eq!(map2.read_vertex(1), Some(Vertex2(3.0, 4.0)));
}

#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "different SserpTarget")]
fn cross_map_access_panics_in_debug() {
    use crate::cmap::{CMap2, CMapBuilder};

    let map1: CMap2<f64> = CMapBuilder::<2>::from_n_darts(2).build().unwrap();
    let map2: CMap2<f64> = CMapBuilder::<2>::from_n_darts(2).build().unwrap();
    atomically(&map1, |tx| map2.beta_tx::<1>(tx, 1));
}
