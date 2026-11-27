//! Parallel OS page-cache warmer for multi-GB GGUF files.
//!
//! On Apple Silicon (unified memory + mmap) and Linux, `llama-server --load-mode mmap` maps weights
//! with zero copy, but cold starts from NVMe suffer small random page faults during the first token
//! pass. Reading the GGUF file sequentially across multiple threads saturates NVMe bandwidth (~4–5 GB/s
//! on M1 Max) so subsequent `mmap` loads and first-token inference hit warm RAM pages immediately.

use anyhow::{Context, Result};
use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct WarmStats {
    pub bytes: u64,
    pub elapsed: Duration,
}

impl WarmStats {
    pub fn gb_per_sec(&self) -> f64 {
        let s = self.elapsed.as_secs_f64();
        if s <= 0.0 {
            0.0
        } else {
            (self.bytes as f64 / 1e9) / s
        }
    }
}

/// Sequentially read `path` into the OS page cache using `threads` parallel chunk readers.
/// Never fails on partial/EOF edge cases; returns bytes touched and elapsed time.
pub fn warm_file(path: &Path, threads: usize) -> Result<WarmStats> {
    let t0 = Instant::now();
    let meta = std::fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    let total = meta.len();
    if total == 0 {
        return Ok(WarmStats {
            bytes: 0,
            elapsed: t0.elapsed(),
        });
    }
    let n_threads = threads
        .clamp(1, 8)
        .min(((total / (16 << 20)) as usize).max(1));
    let chunk_per_thread = total.div_ceil(n_threads as u64);
    let read_total = Arc::new(AtomicU64::new(0));

    std::thread::scope(|scope| {
        for idx in 0..n_threads {
            let start = idx as u64 * chunk_per_thread;
            if start >= total {
                break;
            }
            let end = (start + chunk_per_thread).min(total);
            let counter = read_total.clone();
            scope.spawn(move || {
                let Ok(file) = File::open(path) else { return };
                let mut buf = vec![0u8; 4 << 20]; // 4 MiB sequential reads
                let mut pos = start;
                while pos < end {
                    let want = ((end - pos) as usize).min(buf.len());
                    match read_at(&file, &mut buf[..want], pos) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            // Touch one byte per 16 KiB page so the compiler cannot elide the read.
                            std::hint::black_box(buf[0]);
                            pos += n as u64;
                            counter.fetch_add(n as u64, Ordering::Relaxed);
                        }
                    }
                }
            });
        }
    });

    Ok(WarmStats {
        bytes: read_total.load(Ordering::Relaxed),
        elapsed: t0.elapsed(),
    })
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}

#[cfg(not(unix))]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = file.try_clone()?;
    f.seek(SeekFrom::Start(offset))?;
    f.read(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warms_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("weights.gguf");
        std::fs::write(&p, vec![42u8; 256 * 1024]).unwrap();
        let st = warm_file(&p, 4).unwrap();
        assert_eq!(st.bytes, 256 * 1024);
    }
}
