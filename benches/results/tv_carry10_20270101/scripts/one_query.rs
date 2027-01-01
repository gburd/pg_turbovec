//! Time of one query over a small index, on a one-thread pool: the shape of an
//! inverted-file scan, whose probed rows stay under the block-parallel gate.
//!
//! Run: cargo run --release --example one_query [dim] [bits]

use rand::{Rng, SeedableRng};
use std::hint::black_box;
use std::time::Instant;
use turbovec::TurboQuantIndex;

fn main() {
    let arg = |i: usize, d: usize| std::env::args().nth(i).map_or(d, |a| a.parse().unwrap());
    let (dim, bits) = (arg(1, 768), arg(2, 4));
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(1);
    let mut rows = |n: usize| -> Vec<f32> { (0..n * dim).map(|_| rng.gen_range(-1.0..1.0)).collect() };
    let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
    for n in [32usize, 1_000, 4_000, 16_000, 32_000] {
        let mut index = TurboQuantIndex::new(dim, bits).unwrap();
        index.add(&rows(n));
        let query = rows(1);
        let us = pool.install(|| {
            index.prepare();
            let mut best = f64::MAX;
            for _ in 0..400 {
                let t = Instant::now();
                black_box(index.search(black_box(&query), 32));
                best = best.min(t.elapsed().as_secs_f64() * 1e6);
            }
            let r = index.search(&query, 32);
            let digest = r.scores.iter().zip(&r.indices).fold(0u64, |h, (s, i)| {
                h.wrapping_mul(0x100000001b3) ^ u64::from(s.to_bits()) ^ ((*i as u64) << 32)
            });
            format!("{best:9.1} us  digest {digest:016x}")
        });
        println!("dim {dim} bits {bits} n {n:6}: {us}");
    }
}
