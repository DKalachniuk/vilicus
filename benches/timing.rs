use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use std::time::Instant;

/// Optional scheduler contention, confined to this benchmark process.
pub struct CpuLoad {
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
}

impl CpuLoad {
    pub fn from_env() -> Self {
        let count = std::env::var("VILICUS_BENCH_CPU_WORKERS")
            .map_or(0, |v| v.parse::<usize>().expect("CPU worker count"));
        assert!(count <= thread::available_parallelism().map_or(1, usize::from));
        let mut load = Self {
            stop: Arc::default(),
            workers: Vec::new(),
        };
        for _ in 0..count {
            let stop = load.stop.clone();
            load.workers.push(thread::spawn(move || {
                let mut value = 1u64;
                while !stop.load(Ordering::Relaxed) {
                    for _ in 0..1024 {
                        value = std::hint::black_box(value.wrapping_mul(3).wrapping_add(1));
                    }
                }
            }));
        }
        load
    }
}

impl Drop for CpuLoad {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for worker in self.workers.drain(..) {
            worker.join().unwrap();
        }
    }
}

/// Time one complete operation per sample, after five warmups. The runner reads these rows.
pub fn measure(name: &str, samples: usize, mut operation: impl FnMut()) {
    for _ in 0..5 {
        operation();
    }
    let mut times = Vec::with_capacity(samples);
    for _ in 0..samples {
        let start = Instant::now();
        operation();
        times.push(start.elapsed().as_secs_f64() * 1_000.0);
    }
    report(name, &mut times);
}

pub fn report(name: &str, times: &mut [f64]) {
    let samples = times.len();
    times.sort_by(f64::total_cmp);
    let median = times[samples / 2];
    let p95 = times[(95 * samples).div_ceil(100) - 1];
    println!(
        r#"VILICUS_BENCH {{"case":"{name}","unit":"ms","samples":{samples},"median":{median},"p95":{p95}}}"#
    );
}
