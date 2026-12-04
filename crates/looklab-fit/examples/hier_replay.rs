// SPDX-License-Identifier: AGPL-3.0-or-later

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    use std::num::NonZeroUsize;
    use std::path::Path;

    use anyhow::{Context, ensure};
    use looklab_fit::FitThreads;
    use looklab_fit::hierarchical::replay::replay;

    let mut args = std::env::args_os().skip(1);
    let capture = args
        .next()
        .context("usage: hier_replay <capture.cbor> <threads>")?;
    let threads = args.next().context("missing thread count")?;
    ensure!(
        args.next().is_none(),
        "expected one capture and one thread count"
    );
    let threads = threads
        .to_str()
        .context("invalid thread count")?
        .parse::<NonZeroUsize>()?;
    let report = replay(Path::new(&capture), FitThreads::new(threads))?;
    let max_rss = max_rss_kib()?;
    let wall = report.wall_time.as_secs_f64();
    println!(
        "phase={} threads={threads} wall_seconds={wall:.6} load_seconds={:.6} phase_seconds={:.6} max_rss_kib={max_rss} sha256={}",
        report.phase.label(),
        report.load_time.as_secs_f64(),
        report.phase_time.as_secs_f64(),
        report.digest,
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn max_rss_kib() -> std::io::Result<libc::c_long> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage initializes the writable rusage on success.
    unsafe {
        if libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(usage.assume_init().ru_maxrss)
    }
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn reads_process_peak_rss() {
    assert!(max_rss_kib().unwrap() > 0);
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("hier_replay requires Linux");
    std::process::exit(1);
}
