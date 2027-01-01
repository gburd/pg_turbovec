//! Time to prepare an index for its first search, one thread, above the size where searches are staged.
use std::time::Instant;
fn main() {
    let pool = rayon::ThreadPoolBuilder::new().num_threads(1).build().unwrap();
    for (n, bits, dim) in [(33_000, 4, 768), (60_000, 4, 768), (60_000, 4, 1536), (60_000, 2, 768)] {
        let packed: Vec<u8> = (0..n * bits * dim / 8).map(|i| (i as u32).wrapping_mul(2654435761).to_be_bytes()[0]).collect();
        let mut best = f64::MAX; let mut h = 0u64;
        for _ in 0..15 {
            let ix = turbovec::TurboQuantIndex::from_parts(Some(dim), bits, n, packed.clone(), vec![1.0; n], vec![], vec![]).unwrap();
            let t = Instant::now(); pool.install(|| ix.prepare()); best = best.min(t.elapsed().as_secs_f64() * 1e3);
            let q: Vec<f32> = (0..dim).map(|i| (i as f32 * 0.37).sin()).collect(); let r = pool.install(|| ix.search(&q, 50));
            h = r.indices.iter().zip(&r.scores).fold(0, |h, (i, s)| h.wrapping_mul(0x100000001b3) ^ *i as u64 ^ ((s.to_bits() as u64) << 32));
        }
        println!("n {n:6} bits {bits} dim {dim:4}: {best:8.2} ms  digest {h:016x}");
    }
}
