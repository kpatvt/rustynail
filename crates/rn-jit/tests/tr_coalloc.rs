//! Section 111A-T (T1): tables born with a small hash part are ONE block (header + nodes, rn-core `Heap::new_table_co`). The layout equality
//! with the two-step construction is a unit test of rn-core (`tests_table::coalloc_matches_two_step`); this file repeats it through the public
//! API with the rn-core mutants applied (`apply_vm_mutants`) and adds the accounting of dead tables, so that it is the detector of
//! `coalloc_free_hdr`, `coalloc_moveout_count` and `coalloc_lastfree_off`. 5.5 only: the 5.4 build keeps the two-step tables.
#![cfg(feature = "trace")]
#![cfg(not(rustynail_lua54))]

use rn_core::heap::Heap;
use rn_core::table::TableRef;
use rn_core::value::Value;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545F4914F6CDD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn order(t: TableRef) -> Vec<String> {
    let mut v = Vec::new();
    let mut k = Value::NIL;
    while let Some((nk, nv)) = t.next(&k).unwrap() {
        v.push(format!("{nk:?}={nv:?}"));
        k = nk;
    }
    v
}

fn lockstep(seed: u64, ops: usize) {
    let mut h = Heap::with_allocator(Box::new(rn_core::alloc::PoolAllocator::new()), 7).unwrap();
    let mut r = Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
    let keys: Vec<Value> = (0..40)
        .map(|i| Value::string(h.new_str(format!("k{i}").as_bytes()).unwrap()))
        .collect();
    let mut tables: Vec<(TableRef, TableRef)> = Vec::new();
    let mut counter = 0i64;
    for step in 0..ops {
        if step % 19 == 0 {
            let nh = 1 + r.below(8) as u32;
            let b0 = h.total_bytes();
            let co = h.new_table_co(nh).expect("co-allocated");
            let b1 = h.total_bytes();
            let plain = h.new_table().unwrap();
            plain.resize(&mut h, 0, nh).unwrap();
            assert_eq!(b1 - b0, h.total_bytes() - b1, "seed {seed}: birth bytes");
            tables.push((co, plain));
        }
        let (co, plain) = *tables.last().unwrap();
        let key = if r.below(9) == 0 {
            Value::int(r.below(5) as i64 + 1)
        } else {
            keys[r.below(keys.len() as u64) as usize]
        };
        counter += 1;
        let val = if r.below(7) == 0 {
            Value::NIL
        } else {
            Value::int(counter)
        };
        let mut d = [0usize; 2];
        for (j, t) in [co, plain].into_iter().enumerate() {
            let before = h.total_bytes();
            t.set(&mut h, &key, &val).unwrap();
            d[j] = h.total_bytes().wrapping_sub(before);
        }
        assert_eq!(d[0], d[1], "seed {seed} step {step}: accounted bytes");
        assert_eq!(
            co.hash_image(),
            plain.hash_image(),
            "seed {seed} step {step}: node layout"
        );
        assert_eq!(order(co), order(plain), "seed {seed} step {step}: order");
    }
    // every object dies: what stays accounted (the string table's vector) is what a heap that never had the tables keeps
    drop(tables);
    let left = h.free_all_objects_for_tests();
    let mut twin = Heap::with_allocator(Box::new(rn_core::alloc::PoolAllocator::new()), 7).unwrap();
    for i in 0..40 {
        twin.new_str(format!("k{i}").as_bytes()).unwrap();
    }
    assert_eq!(
        left,
        twin.free_all_objects_for_tests(),
        "seed {seed}: dead tables give every byte back"
    );
}

#[test]
fn coalloc_matches_two_step_and_counts() {
    #[cfg(feature = "tr_mutants")]
    rn_jit::tr::mutants::apply_vm_mutants();
    rn_core::table::set_coalloc(rn_core::table::COALLOC_MAX);
    for seed in 1..=200 {
        lockstep(seed, 150);
    }
}
