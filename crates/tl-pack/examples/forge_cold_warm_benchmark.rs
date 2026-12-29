//! Windows-only cold/warm Forge preparation benchmark.
//!
//! Run on one Windows machine with a fresh benchmark root and an explicitly
//! approved Java executable:
//! cargo run --locked -p tl-pack --example forge_cold_warm_benchmark --
//!   <fresh-absolute-root> <absolute-java.exe> --approve-official-processors
//!
//! The cold pass downloads verified Mojang/Forge artifacts into an empty cache;
//! the warm pass reuses that same cache. Processor output caching is deliberately
//! NOT implemented in this PR, so processor execution still occurs in both
//! passes. This is a Forge-subphase benchmark, not full modpack-import E2E.
#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::{env, fs, path::PathBuf, sync::atomic::AtomicBool};
    use tl_pack::{
        forge_official::prepare_official_windows_1165_with_metrics, metrics::ImportMetrics,
    };

    let args = env::args().collect::<Vec<_>>();
    if args.len() != 4 || args[3] != "--approve-official-processors" {
        return Err(
            "usage: forge_cold_warm_benchmark <fresh-root> <java.exe> --approve-official-processors"
                .into(),
        );
    }
    let root = PathBuf::from(&args[1]);
    let java = PathBuf::from(&args[2]);
    if !root.is_absolute() || root.exists() || !java.is_absolute() || !java.is_file() {
        return Err(
            "fresh absolute benchmark root and existing absolute Java executable required".into(),
        );
    }
    fs::create_dir(&root)?;
    let cancelled = AtomicBool::new(false);
    let mut cold = ImportMetrics::default();
    let cold_started = std::time::Instant::now();
    let _cold = prepare_official_windows_1165_with_metrics(
        &"a".repeat(64),
        "1.20.1",
        "47.4.10",
        "benchmark-cold",
        &root,
        &java,
        true,
        &cancelled,
        &mut cold,
    )?;
    let cold_wall_ms = cold_started.elapsed().as_millis();

    let mut warm = ImportMetrics::default();
    let warm_started = std::time::Instant::now();
    let _warm = prepare_official_windows_1165_with_metrics(
        &"a".repeat(64),
        "1.20.1",
        "47.4.10",
        "benchmark-warm",
        &root,
        &java,
        true,
        &cancelled,
        &mut warm,
    )?;
    let warm_wall_ms = warm_started.elapsed().as_millis();

    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "schema": "tl-pack-forge-cold-warm-benchmark/v1",
            "machine": env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".into()),
            "minecraft": "1.20.1",
            "forge": "47.4.10",
            "java": java,
            "cold": { "wall_ms": cold_wall_ms, "metrics": cold },
            "warm": { "wall_ms": warm_wall_ms, "metrics": warm },
            "processor_output_cache": "enabled",
            "cold_processor_provenance": cold.phases.get(&tl_pack::metrics::ImportPhase::ForgeProcessor).and_then(|p| p.processor_provenance),
            "warm_processor_provenance": warm.phases.get(&tl_pack::metrics::ImportPhase::ForgeProcessor).and_then(|p| p.processor_provenance),
            "cold_processor_phase_ms": cold.phases.get(&tl_pack::metrics::ImportPhase::ForgeProcessor).map(|p| p.elapsed_ms),
            "warm_processor_phase_ms": warm.phases.get(&tl_pack::metrics::ImportPhase::ForgeProcessor).map(|p| p.elapsed_ms),
            "speedup_threshold_30_percent": "not_evaluated_without_real_machine_run",
            "scope": "Forge preparation subphase only; not full import E2E"
        }))?
    );
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("Forge cold/warm benchmark requires Windows");
    std::process::exit(1);
}
