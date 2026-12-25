//! Detection accuracy eval (ported from package-detection-eval/run-eval.js).
//!
//! Images in package-detection-eval/no-package (expected false) and
//! package-detection-eval/package-exists (expected true) each run
//! RUNS_PER_IMAGE times, at most MAX_REQUESTS_PER_SECOND starts per second.

use crate::detector::Detector;
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const RUNS_PER_IMAGE: usize = 3;
const MAX_REQUESTS_PER_SECOND: u64 = 10;
const TOKEN_SAMPLE_SIZE: usize = 8;
// gemini-3.1-flash-lite input rate, and the production model-call volume
// measured on the server. Keep LOOP_SECONDS in step with --loop in
// eufy-capture.service. The pre-filter answers ~98% of captures from the
// previous verdict, so costing one call per capture overstates it ~50x.
const INPUT_COST_PER_MTOK: f64 = 0.25;
const LOOP_SECONDS: f64 = 60.0;
const PRE_FILTER_PASS_RATE: f64 = 0.02;

fn images(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| matches!(e.to_lowercase().as_str(), "jpg" | "jpeg" | "png"))
        })
        .collect();
    v.sort();
    v
}

fn pct(n: usize, total: usize) -> String {
    if total == 0 {
        return "0% (0/0)".into();
    }
    format!("{:.1}% ({n}/{total})", n as f64 / total as f64 * 100.0)
}

struct Outcome {
    image: String,
    expected: bool,
    detected: Option<bool>,
    confidence: Option<String>,
    description: Option<String>,
    error: Option<String>,
}

pub async fn run() -> Result<()> {
    let root = Path::new("package-detection-eval");
    let no_pkg = images(&root.join("no-package"));
    let pkg = images(&root.join("package-exists"));
    let sep = "=".repeat(60);
    println!("Package Detection Evaluation\n\n{sep}");
    println!("\nFound {} no-package images", no_pkg.len());
    println!("Found {} package-exists images", pkg.len());
    let total = no_pkg.len() + pkg.len();
    println!("Total runs: {}\n", total * RUNS_PER_IMAGE);
    if total == 0 {
        bail!("No images found under {}", root.display());
    }
    let detector = Arc::new(Detector::new());

    // countTokens is free, so measure cost before spending on accuracy runs.
    let mut counts = Vec::new();
    let mut dims = String::from("unknown");
    for p in no_pkg.iter().chain(&pkg).take(TOKEN_SAMPLE_SIZE) {
        let r = match crate::image_proc::load(p) {
            Ok(img) => detector.count_tokens(&img).await,
            Err(e) => Err(e),
        };
        match r {
            Ok((t, w, h)) => {
                counts.push(t);
                dims = format!("{w}x{h}");
            }
            Err(e) => println!("\nToken measurement skipped for {}: {e}", p.display()),
        }
    }

    println!("Running evaluations...");
    let mut set = tokio::task::JoinSet::new();
    let jobs: Vec<(PathBuf, bool)> = no_pkg
        .iter()
        .map(|p| (p.clone(), false))
        .chain(pkg.iter().map(|p| (p.clone(), true)))
        .flat_map(|j| std::iter::repeat(j).take(RUNS_PER_IMAGE))
        .collect();
    let n_jobs = jobs.len();
    for (i, (path, expected)) in jobs.into_iter().enumerate() {
        let d = detector.clone();
        set.spawn(async move {
            tokio::time::sleep(Duration::from_millis(i as u64 * 1000 / MAX_REQUESTS_PER_SECOND)).await;
            let image = path.file_name().unwrap().to_string_lossy().to_string();
            let r = match crate::image_proc::load(&path) {
                Ok(img) => d.detect(&img, &path.display().to_string()).await,
                Err(e) => Err(e),
            };
            match r {
                Ok(r) => Outcome {
                    image,
                    expected,
                    detected: Some(r.package_detected),
                    confidence: Some(r.confidence),
                    description: Some(r.description),
                    error: None,
                },
                Err(e) => Outcome { image, expected, detected: None, confidence: None, description: None, error: Some(e.to_string()) },
            }
        });
    }
    let mut results = Vec::new();
    while let Some(r) = set.join_next().await {
        results.push(r?);
        eprint!("\rProgress: {}/{n_jobs}", results.len());
    }
    eprintln!();

    let (mut tp, mut tn, mut fp, mut fneg) = (0, 0, 0, 0);
    let mut failures = Vec::new();
    for r in &results {
        match (r.expected, r.detected) {
            (_, None) => failures.push(r),
            (true, Some(true)) => tp += 1,
            (false, Some(false)) => tn += 1,
            (false, Some(true)) => {
                fp += 1;
                failures.push(r)
            }
            (true, Some(false)) => {
                fneg += 1;
                failures.push(r)
            }
        }
    }
    println!("\n{sep}\nCONFUSION MATRIX\n{sep}");
    println!("\nTrue Positive:  {}", pct(tp, tp + fneg));
    println!("False Negative: {}", pct(fneg, tp + fneg));
    println!("True Negative:  {}", pct(tn, tn + fp));
    println!("False Positive: {}", pct(fp, tn + fp));
    let valid = tp + tn + fp + fneg;
    let acc = if valid > 0 { (tp + tn) as f64 / valid as f64 * 100.0 } else { 0.0 };
    println!("\nOverall Accuracy: {acc:.1}%");

    if !counts.is_empty() {
        let mean = counts.iter().sum::<u64>() as f64 / counts.len() as f64;
        let captures = 30.4 * 24.0 * 3600.0 / LOOP_SECONDS;
        let calls = captures * PRE_FILTER_PASS_RATE;
        println!("\n{sep}\nINPUT COST\n{sep}");
        println!("\nCrop width:        {}px", crate::image_proc::target_width());
        println!("Image sent:        {dims}");
        println!(
            "Prompt tokens:     {mean:.0} (min {}, max {}, n={})",
            counts.iter().min().unwrap(),
            counts.iter().max().unwrap(),
            counts.len()
        );
        println!(
            "Monthly input:     ${:.2} at ~{:.0} model calls/mo",
            mean * calls * INPUT_COST_PER_MTOK / 1_000_000.0,
            calls
        );
        println!(
            "                   ({captures:.0} captures/mo, {:.0}% reach the model)",
            PRE_FILTER_PASS_RATE * 100.0
        );
    }
    if !failures.is_empty() {
        println!("\n{sep}\nFAILURES\n{sep}");
        for f in &failures {
            println!("\n{}:\n  Expected: {}\n  Got: {}", f.image, f.expected, f.detected.map_or("null".into(), |d| d.to_string()));
            if let Some(c) = &f.confidence {
                println!("  Confidence: {c}");
            }
            if let Some(d) = f.description.as_ref().filter(|d| !d.is_empty()) {
                println!("  Description: {d}");
            }
            if let Some(e) = &f.error {
                println!("  Error: {e}");
            }
        }
    }
    println!("\n");
    if !failures.is_empty() {
        std::process::exit(1);
    }
    Ok(())
}
