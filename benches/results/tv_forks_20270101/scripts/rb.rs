//! Time of `repack` alone, one thread: what a scan of a few cells pays per query.
use std::{hint::black_box, time::Instant};
fn main() {
    let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
    for (n, bits, dim) in [(64, 4, 768), (1_000, 4, 768), (16_000, 4, 768), (16_000, 4, 1536), (16_000, 2, 768), (16_000, 3, 768), (16_000, 4, 384)] {
        let packed: Vec<u8> = (0..n * bits * dim / 8).map(|i| (i as u32).wrapping_mul(2654435761).to_be_bytes()[0]).collect();
        let (mut best, mut h) = (f64::MAX, 0u64);
        for _ in 0..60 {
            let t = Instant::now();
            let (b, _) = pool.install(|| turbovec::pack::repack(black_box(&packed), n, bits, dim));
            best = best.min(t.elapsed().as_secs_f64() * 1e6);
            h = b.iter().fold(0u64, |h, &x| h.wrapping_mul(0x100000001b3) ^ x as u64);
        }
        println!("n {n:6} bits {bits} dim {dim:4}: {best:9.1} us  {:5.2} GB/s  digest {h:016x}", packed.len() as f64 / best / 1e3);
    }
}
