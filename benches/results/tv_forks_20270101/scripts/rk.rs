//! rk <vectors.f32> <dim> <n> <queries.f32> <nq> <truth.u32 (nq x 1000)> <bits> <threads> <mode>
//! Lone and batched staged searches: overlap with the whole-index scan (run with
//! TURBOVEC_{2,4}BIT_PLANES=0 and mode `save`), recall against true neighbours, and time.
use std::time::Instant;
fn f32s(p: &str, n: usize) -> Vec<f32> {
    let b = std::fs::read(p).unwrap();
    b[..n * 4].chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect()
}
fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let u = |i: usize| a[i].parse::<usize>().unwrap();
    let (dim, n, nq, bits, threads, mode) = (u(1), u(2), u(4), u(6), u(7), a[8].as_str());
    let (x, q) = (f32s(&a[0], n * dim), f32s(&a[3], nq * dim));
    let truth: Vec<i64> = std::fs::read(&a[5]).unwrap().chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap()) as i64).collect();
    let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
    let mut ix = turbovec::TurboQuantIndex::new(dim, bits).unwrap();
    ix.add(&x);
    for k in [10usize, 64, 128, 512, 1000] {
        let path = format!("/tmp/rk_scan_{bits}_{n}_{dim}_{k}");
        let (lone, us) = pool.install(|| {
            ix.prepare();
            let run = |q: &[f32]| ix.search(q, k);
            for c in q.chunks(dim).take(50) { run(c); }
            let (mut ids, mut us) = (Vec::new(), Vec::new());
            for c in q.chunks(dim) {
                let mut best = f64::MAX; let mut r = None;
                for _ in 0..3 { let t = Instant::now(); r = Some(run(c)); best = best.min(t.elapsed().as_secs_f64() * 1e6); }
                ids.extend(r.unwrap().indices); us.push(best);
            }
            us.sort_by(|a, b| a.partial_cmp(b).unwrap()); (ids, us)
        });
        if mode == "save" { std::fs::write(&path, lone.iter().flat_map(|i| i.to_le_bytes()).collect::<Vec<u8>>()).unwrap(); }
        let scan: Vec<i64> = std::fs::read(&path).unwrap().chunks_exact(8).map(|c| i64::from_le_bytes(c.try_into().unwrap())).collect();
        let batch = pool.install(|| ix.search(&q, k)).indices;
        let miss = |got: &[i64], want: &[i64], stride: usize| -> f64 {
            let mut m = 0; for i in 0..nq { let s: std::collections::HashSet<_> = got[i * k..(i + 1) * k].iter().collect(); m += want[i * stride..i * stride + k].iter().filter(|w| !s.contains(w)).count(); } 100.0 * m as f64 / (nq * k) as f64 };
        // What PostgreSQL returns: the exact best ten of the k candidates.
        let top10 = |got: &[i64]| -> f64 { let mut h = 0; for i in 0..nq { let s: std::collections::HashSet<_> = got[i * k..(i + 1) * k].iter().collect(); h += truth[i * 1000..i * 1000 + 10].iter().filter(|t| s.contains(t)).count(); } h as f64 / (nq * 10) as f64 };
        let differ = (0..nq).filter(|i| lone[i * k..(i + 1) * k] != batch[i * k..(i + 1) * k]).count();
        println!("bits {bits} n {n} k {k:4}: missed of the whole scan's top k: alone {:.3}% batch {:.3}%   recall@k alone {:.4} batch {:.4}   true top-10 among the k: alone {:.4} batch {:.4}   queries whose rows differ alone/batch {differ}/{nq}   p50 {:.0} us p95 {:.0} us",
            miss(&lone, &scan, k), miss(&batch, &scan, k), 1.0 - miss(&lone, &truth, 1000) / 100.0, 1.0 - miss(&batch, &truth, 1000) / 100.0, top10(&lone), top10(&batch), us[nq / 2], us[nq * 95 / 100]);
    }
}
