use anyhow::Result;
use pfs_core::{Catalog, Filter};
use serde_json::json;
use std::{fs, time::Instant};

fn sample(mut action: impl FnMut() -> Result<()>) -> Result<[f64; 2]> {
    let mut samples = Vec::new();
    for _ in 0..21 {
        let start = Instant::now();
        action()?;
        samples.push(start.elapsed().as_secs_f64() * 1000.);
    }
    samples.sort_by(f64::total_cmp);
    Ok([samples[10], samples[19]])
}
fn main() -> Result<()> {
    let n: usize = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "10000".into())
        .parse()?;
    let tmp = tempfile::tempdir()?;
    let src = tmp.path().join("src");
    for i in 0..n {
        let dir = src.join((i / 1000).to_string());
        if i % 1000 == 0 {
            fs::create_dir_all(&dir)?;
        }
        let ext = ["jpg", "mp3", "pdf", "mp4", "zip", "md"][i % 6];
        fs::write(
            dir.join(format!("item-{i:06}.{ext}")),
            format!("{:016}", i % 9901),
        )?;
    }
    let c = Catalog::open(&tmp.path().join("db"))?;
    c.attach(&src, false)?;
    let start = Instant::now();
    let scan = c.scan(|_| Ok(()))?;
    let first = start.elapsed().as_secs_f64();
    let filter = Filter::default();
    let cursor = c.query(&filter, None, 100)?.cursor;
    let page = sample(|| {
        let _ = c.query(&filter, cursor.as_deref(), 100)?;
        Ok(())
    })?;
    let uncached = sample(|| {
        let _ = c.uncached_facets(&filter)?;
        Ok(())
    })?;
    let _ = c.facets(&filter)?;
    let facets = sample(|| {
        let _ = c.facets(&filter)?;
        Ok(())
    })?;
    let start = Instant::now();
    let second = c.scan(|_| Ok(()))?;
    let rescan = start.elapsed().as_secs_f64();
    let db = &c.home.clone();
    drop(c);
    let size = fs::metadata(db.join("index.sqlite"))?.len();
    let rss = peak_rss()?;
    println!(
        "{}",
        json!({"files":n,"first_s":first,"rescan_s":rescan,"reads":scan.reads,"repeated_reads":second.reads,"database_bytes":size,"page_ms":page,"facets_cached_ms":facets,"facets_uncached_ms":uncached,"maxrss":rss})
    );
    Ok(())
}

#[cfg(unix)]
fn peak_rss() -> Result<i64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage initializes the whole struct on success.
    let rss = unsafe {
        anyhow::ensure!(libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) == 0);
        usage.assume_init().ru_maxrss
    };
    Ok(rss)
}

#[cfg(windows)]
fn peak_rss() -> Result<usize> {
    use std::{ffi::c_void, mem::size_of};
    #[repr(C)]
    struct ProcessMemoryCounters {
        size: u32,
        page_faults: u32,
        peak_working_set: usize,
        other_counters: [usize; 7],
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut c_void,
            counters: *mut ProcessMemoryCounters,
            size: u32,
        ) -> i32;
    }
    let size = size_of::<ProcessMemoryCounters>() as u32;
    let mut counters = ProcessMemoryCounters {
        size,
        page_faults: 0,
        peak_working_set: 0,
        other_counters: [0; 7],
    };
    // SAFETY: the current process pseudo-handle remains valid, and the writable
    // PROCESS_MEMORY_COUNTERS buffer spans the entire length passed to the OS.
    if unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(counters.peak_working_set)
}
