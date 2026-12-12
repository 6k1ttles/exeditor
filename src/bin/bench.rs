//! Reproducible measurements of the same engine used by the desktop application.
use anyhow::{bail, Context, Result};
use exeditor::{
    index::SparseIndex,
    jobs::{run_index, run_search, IoMode, JobControl, JobProgress, SearchQuery, SearchState},
    storage::{CsvOptions, Source},
};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
    time::Instant,
};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let path = match args.next() {
        Some(s) if s != "--help" && s != "-h" => PathBuf::from(s),
        _ => {
            println!("exeditor-bench PATH [--scan | --nav] [--search TEXT] [--ignore-case] [--lookups N] [--mode quiet|balanced|fast]\n--nav uses the GUI navigation cache. --scan always measures a fresh in-memory index.");
            return Ok(());
        }
    };
    let mut scan = false;
    let mut navigation = false;
    let mut search = None;
    let mut case_sensitive = true;
    let mut lookups = 100usize;
    let mut mode = IoMode::Fast;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--scan" => scan = true,
            "--nav" => navigation = true,
            "--ignore-case" => case_sensitive = false,
            "--search" => search = Some(args.next().context("missing search text")?),
            "--lookups" => lookups = args.next().context("missing lookup count")?.parse()?,
            "--mode" => {
                mode = match args.next().as_deref() {
                    Some("quiet") => IoMode::Quiet,
                    Some("balanced") => IoMode::Balanced,
                    Some("fast") => IoMode::Fast,
                    _ => bail!("mode must be quiet, balanced, or fast"),
                }
            }
            _ => bail!("unknown argument: {arg}"),
        }
    }
    if navigation && scan {
        bail!("choose either --nav or --scan");
    }
    let opening = Instant::now();
    let source = Source::open(&path, CsvOptions::default())?;
    let open_ms = opening.elapsed().as_secs_f64() * 1000.0;
    let index = Arc::new(RwLock::new(if navigation {
        SparseIndex::open(&source)
    } else {
        SparseIndex::new(65_536)
    }));
    let lookup_ms = opening.elapsed().as_secs_f64() * 1000.0 - open_ms;
    let started = Instant::now();
    let mut reader = source.reader();
    let mut offset = 0;
    let mut preview_rows = 0;
    let mut checksum = 0usize;
    for _ in 0..128 {
        let Some(record) = reader.next_record(offset)? else {
            break;
        };
        let fields =
            exeditor::csv::decode_record_at(&record.bytes, &source.options, preview_rows == 0)?;
        checksum += fields.iter().map(String::len).sum::<usize>();
        offset = record.next_offset;
        preview_rows += 1;
    }
    println!(
        "file_bytes={} open_ms={open_ms:.3} first_page_ms={:.3} preview_rows={preview_rows}",
        source.len,
        started.elapsed().as_secs_f64() * 1000.0
    );
    drop(reader);
    if scan || navigation {
        let progress = Arc::new(Mutex::new(JobProgress::default()));
        let scan_start = Instant::now();
        let needs_job = index.read().unwrap().needs_index_job();
        if needs_job {
            run_index(
                source.clone(),
                index.clone(),
                Arc::new(JobControl::new(mode)),
                progress,
            )?;
        }
        let seconds = scan_start.elapsed().as_secs_f64();
        let index = index.read().unwrap();
        if navigation {
            println!(
                "nav={:?} index_job={needs_job} nav_lookup_ms={lookup_ms:.3} job_ms={:.3} ready_ms={:.3} rows={} index_bytes={} index_stride={}",
                index.navigation(), seconds * 1000.0, opening.elapsed().as_secs_f64() * 1000.0,
                index.rows(), index.memory_bytes(), index.stride()
            );
        } else {
            println!(
                "scan_seconds={seconds:.4} scan_MiB_s={:.2} rows={} index_bytes={} index_stride={}",
                source.len as f64 / (1024.0 * 1024.0) / seconds,
                index.rows(),
                index.memory_bytes(),
                index.stride()
            );
        }
        if index.rows() > 0 && lookups > 0 {
            let mut latencies = Vec::with_capacity(lookups.min(100_000));
            let mut reader = source.reader();
            let mut seed = 0x76543210fedcba98u64;
            for _ in 0..lookups.min(100_000) {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let target = seed % index.rows();
                let (mut row, mut offset) = index.anchor(target);
                let started = Instant::now();
                loop {
                    let record = reader
                        .next_record(offset)?
                        .context("index points outside file")?;
                    if row == target {
                        checksum = checksum.wrapping_add(record.bytes.len());
                        break;
                    }
                    offset = record.next_offset;
                    row += 1;
                }
                latencies.push(started.elapsed().as_secs_f64() * 1000.0);
            }
            latencies.sort_by(f64::total_cmp);
            println!(
                "lookup_count={} lookup_p50_ms={:.3} lookup_p95_ms={:.3}",
                latencies.len(),
                latencies[latencies.len() / 2],
                latencies[(latencies.len() * 95 / 100).min(latencies.len() - 1)]
            );
        }
    }
    if let Some(text) = search {
        let state = Arc::new(Mutex::new(SearchState::default()));
        let started = Instant::now();
        run_search(
            source.clone(),
            index,
            Default::default(),
            SearchQuery {
                text,
                column: None,
                case_sensitive,
            },
            250_000,
            Arc::new(JobControl::new(mode)),
            state.clone(),
        )?;
        let seconds = started.elapsed().as_secs_f64();
        let state = state.lock().unwrap();
        println!(
            "search_seconds={seconds:.4} search_MiB_s={:.2} matches={} retained={} truncated={}",
            source.len as f64 / 1_048_576.0 / seconds,
            state.progress.matches,
            state.hits.len(),
            state.progress.truncated
        );
    }
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status
            .lines()
            .filter(|line| line.starts_with("VmHWM:") || line.starts_with("VmRSS:"))
        {
            println!("{line}");
        }
    }
    println!("checksum={checksum}");
    Ok(())
}
