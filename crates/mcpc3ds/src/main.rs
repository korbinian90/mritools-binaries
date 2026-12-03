//! MCPC-3D-S — Multi-Channel Phase Combination CLI
//!
//! Matches the Julia CLI interface from korbinian90/CompileMRI.jl (Mcpc3ds.jl).
//!
//! Reference:
//!   Eckstein, K., et al. (2018). "Computationally Efficient Combination of
//!   Multi-channel Phase Data From Multi-echo Acquisitions (ASPIRE)."
//!   MRM, 79:2996-3006. https://doi.org/10.1002/mrm.26963

use anyhow::{Context, Result};
use clap::Parser;
use mritools_common::{
    fix_ge_phase_slices, parse_echo_times,
    provenance::{Method, Provenance},
    read_nifti_4d, robust_mask, write_nifti_4d, write_nifti_from_4d,
};
use qsm_core::utils::mcpc3ds_single_coil;

/// MCPC-3D-S multi-channel phase combination.
///
/// Removes phase offsets across echoes using the MCPC-3D-S (ASPIRE) algorithm.
/// Matches the Julia CLI interface from korbinian90/CompileMRI.jl.
#[derive(Parser, Debug)]
#[command(
    name = "mcpc3ds",
    about = "MCPC-3D-S multi-channel phase combination",
    after_help = "Research use only. Not a medical device. Not intended for diagnosis, treatment or clinical decisions.",
    version
)]
struct Cli {
    /// The magnitude image (single or multi-echo)
    #[arg(short = 'm', long)]
    magnitude: Option<String>,

    /// The phase image (single or multi-echo)
    #[arg(short = 'p', long)]
    phase: Option<String>,

    /// The output path or filename [default: output]
    #[arg(short = 'o', long, default_value = "output")]
    output: String,

    /// Echo times in [ms]: "[1.5,3.0]" | "3.5:3.5:14"
    #[arg(short = 't', long = "echo-times", num_args = 1..)]
    echo_times: Vec<String>,

    /// Gaussian smoothing sigma in voxels [default: [10,10,5]]
    #[arg(short = 's', long = "smoothing-sigma", num_args = 1..)]
    smoothing_sigma: Vec<String>,

    /// Remove eddy current artefacts (requires >= 3 echoes)
    #[arg(short = 'b', long)]
    bipolar: bool,

    /// Save estimated phase offsets to output folder
    #[arg(long)]
    write_phase_offsets: bool,

    /// Deactivate automatic rescaling of phase images to [-π;π]
    #[arg(long)]
    no_phase_rescale: bool,

    /// Fix GE phase slice-jump artefacts
    #[arg(long)]
    fix_ge_phase: bool,

    /// Save intermediate steps to this folder
    #[arg(long)]
    writesteps: Option<String>,

    /// Verbose output
    #[arg(short = 'v', long)]
    verbose: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    let phase = cli
        .phase
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("--phase / -p is required"))?;

    if cli.verbose {
        eprintln!("MCPC-3D-S");
        eprintln!("  phase:  {}", phase);
        if let Some(ref m) = cli.magnitude {
            eprintln!("  magnitude: {}", m);
        }
        eprintln!("  output: {}", cli.output);
    }

    let output_dir = std::path::Path::new(&cli.output)
        .parent()
        .and_then(|p| p.to_str())
        .unwrap_or(".");
    let output_dir = if output_dir.is_empty() {
        "."
    } else {
        output_dir
    };

    std::fs::create_dir_all(output_dir)
        .with_context(|| format!("Cannot create output directory '{}'", output_dir))?;

    let args: Vec<String> = std::env::args().collect();
    {
        // MCPC-3D-S is the method this tool exists to run, so it is always cited,
        // together with its patent notice.
        let mut prov = Provenance::new("mcpc3ds", &args)
            .setting("output", &cli.output)
            .setting("echo_times", cli.echo_times.join(" "))
            .setting("smoothing_sigma", cli.smoothing_sigma.join(" "))
            .setting("bipolar", cli.bipolar)
            .setting("no_phase_rescale", cli.no_phase_rescale)
            .setting("fix_ge_phase", cli.fix_ge_phase)
            .used(Method::Aspire)
            .optional(Method::Romeo);
        if let Some(p) = cli.phase.as_deref() {
            prov = prov.setting("phase", p).input("phase", p);
        }
        if let Some(m) = cli.magnitude.as_deref() {
            prov = prov.setting("magnitude", m).input("magnitude", m);
        }
        prov.write(output_dir)?;
    }

    // Setup writesteps directory if requested
    if let Some(ref dir) = cli.writesteps {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("Cannot create writesteps directory '{}'", dir))?;
    }

    // Parse echo times
    let echo_times = parse_echo_times(&cli.echo_times).context("Failed to parse --echo-times")?;

    // Load 4D phase image
    let phase_4d =
        read_nifti_4d(phase).with_context(|| format!("Failed to read phase image '{}'", phase))?;

    let (nx, ny, nz) = phase_4d.dims;
    let n_echoes = phase_4d.nt;
    let n_voxels = nx * ny * nz;

    if cli.verbose {
        eprintln!("  dims: {}x{}x{}, {} echoes", nx, ny, nz, n_echoes);
    }

    // Ensure we have enough echo times
    let tes: Vec<f64> = if echo_times.len() >= n_echoes {
        echo_times[..n_echoes].to_vec()
    } else if echo_times.is_empty() {
        (1..=n_echoes).map(|i| i as f64).collect()
    } else {
        echo_times.clone()
    };

    // Rescale phase to [-π; π] if needed
    let mut phases = phase_4d.volumes.clone();
    if !cli.no_phase_rescale {
        for vol in &mut phases {
            rescale_phase(vol);
        }
    }

    // Fix GE phase if requested
    if cli.fix_ge_phase {
        for vol in &mut phases {
            fix_ge_phase_slices(vol, nx, ny, nz);
        }
        if cli.verbose {
            eprintln!("  applied GE phase slice-jump correction");
        }
    }

    // Load magnitude image if provided
    let mags: Vec<Vec<f64>> = if let Some(ref mag_path) = cli.magnitude {
        let mag_4d = read_nifti_4d(mag_path)
            .with_context(|| format!("Failed to read magnitude image '{}'", mag_path))?;

        if mag_4d.dims != phase_4d.dims {
            anyhow::bail!(
                "Magnitude image dimensions {:?} do not match phase dimensions {:?}",
                mag_4d.dims,
                phase_4d.dims
            );
        }
        if mag_4d.nt != phase_4d.nt {
            anyhow::bail!(
                "Magnitude image has {} echoes but phase has {} echoes",
                mag_4d.nt,
                phase_4d.nt
            );
        }

        mag_4d.volumes
    } else {
        vec![vec![1.0; n_voxels]; n_echoes]
    };

    // Build mask from magnitude (use first echo)
    let mask = robust_mask(&mags[0], nx, ny, nz);

    // Parse smoothing sigma
    let sigma = parse_sigma(&cli.smoothing_sigma);

    if cli.verbose {
        eprintln!(
            "  smoothing sigma: [{:.1}, {:.1}, {:.1}]",
            sigma[0], sigma[1], sigma[2]
        );
        let n_mask = mask.iter().filter(|&&v| v == 1).count();
        eprintln!("  mask voxels: {}/{}", n_mask, n_voxels);
    }

    // Ensure at least 2 echoes for MCPC-3D-S
    if n_echoes < 2 {
        anyhow::bail!("MCPC-3D-S requires at least 2 echoes, got {}", n_echoes);
    }

    // Save input phases if writesteps requested
    if let Some(ref dir) = cli.writesteps {
        write_nifti_4d(&format!("{}/input_phases.nii", dir), &phases, &phase_4d)?;
    }

    // Run MCPC-3D-S
    let (mut corrected_phases, phase_offset) =
        mcpc3ds_single_coil(&phases, &mags, &tes, &mask, sigma, [0, 1], nx, ny, nz);

    // Save intermediate offset if writesteps requested
    if let Some(ref dir) = cli.writesteps {
        write_nifti_from_4d(
            &format!("{}/phase_offset.nii", dir),
            &phase_offset,
            &phase_4d,
        )?;
    }

    // Bipolar correction: correct eddy current effects in even echoes
    if cli.bipolar && n_echoes >= 3 {
        bipolar_correction(&mut corrected_phases, &mask, n_voxels);
        if cli.verbose {
            eprintln!("  applied bipolar correction");
        }
        if let Some(ref dir) = cli.writesteps {
            write_nifti_4d(
                &format!("{}/corrected_bipolar.nii", dir),
                &corrected_phases,
                &phase_4d,
            )?;
        }
    } else if cli.bipolar && n_echoes < 3 {
        eprintln!(
            "WARNING: --bipolar requires >= 3 echoes, got {}, skipping",
            n_echoes
        );
    }

    if cli.verbose {
        eprintln!("  MCPC-3D-S phase combination complete");
    }

    // Write output: all corrected phases as 4D (x,y,z,echo)
    let out_path = if cli.output.ends_with(".nii.gz") || cli.output.ends_with(".nii") {
        cli.output.clone()
    } else {
        format!("{}.nii", cli.output)
    };

    write_nifti_4d(&out_path, &corrected_phases, &phase_4d)
        .with_context(|| format!("Failed to write output '{}'", out_path))?;

    if cli.verbose {
        eprintln!("  saved corrected phases to: {}", out_path);
    }

    // Canonical corrected-phase step (post-bipolar if applied, pre-bipolar otherwise)
    if let Some(ref dir) = cli.writesteps {
        write_nifti_4d(
            &format!("{}/corrected.nii", dir),
            &corrected_phases,
            &phase_4d,
        )?;
    }

    // Write phase offsets if requested
    if cli.write_phase_offsets {
        let po_path = derive_path(&out_path, "phase_offset");
        write_nifti_from_4d(&po_path, &phase_offset, &phase_4d)
            .with_context(|| format!("Failed to write phase offsets '{}'", po_path))?;
        if cli.verbose {
            eprintln!("  phase offsets saved to: {}", po_path);
        }
    }

    Ok(())
}

/// Apply bipolar correction for eddy current effects.
///
/// Estimates the eddy current phase from the difference between odd and even
/// echoes and subtracts it from the even echoes.
fn bipolar_correction(phases: &mut [Vec<f64>], mask: &[u8], n_voxels: usize) {
    let n_echoes = phases.len();
    if n_echoes < 3 {
        return;
    }

    // Estimate eddy current phase from odd-index echoes.
    // For each odd echo e (0-based: 1, 3, …) that has neighbours e-1 and e+1,
    // compute the deviation from the linear interpolation of its even neighbours:
    //   eddy[i] += phase[e][i] - (phase[e-1][i] + phase[e+1][i]) / 2
    // The average deviation is then subtracted from all odd echoes.
    let mut eddy_phase = vec![0.0f64; n_voxels];
    let mut count = 0;

    // Use odd-numbered echoes (0-based: 1, 3, 5, ...) vs even-numbered (0, 2, 4, ...)
    for e in (1..n_echoes).step_by(2) {
        if e + 1 < n_echoes {
            for i in 0..n_voxels {
                if mask[i] > 0 {
                    // Expected linear phase from even echoes interpolated
                    let expected = (phases[e - 1][i] + phases[e + 1][i]) / 2.0;
                    eddy_phase[i] += phases[e][i] - expected;
                }
            }
            count += 1;
        }
    }

    if count > 0 {
        for v in eddy_phase.iter_mut().take(n_voxels) {
            *v /= count as f64;
        }

        // Subtract eddy current phase from odd echoes (1-based: 2, 4, 6, ...)
        for e in (1..n_echoes).step_by(2) {
            for i in 0..n_voxels {
                if mask[i] > 0 {
                    phases[e][i] -= eddy_phase[i];
                }
            }
        }
    }
}

/// Rescale phase data to the range [-π, π].
fn rescale_phase(phase: &mut [f64]) {
    let min = phase.iter().cloned().fold(f64::INFINITY, f64::min);
    let max = phase.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    if (max - min).abs() < 1e-10 {
        return;
    }
    let pi = std::f64::consts::PI;
    for v in phase.iter_mut() {
        *v = (*v - min) / (max - min) * 2.0 * pi - pi;
    }
}

/// Parse smoothing sigma from CLI arguments. Default: [10, 10, 5].
fn parse_sigma(args: &[String]) -> [f64; 3] {
    if args.is_empty() {
        return [10.0, 10.0, 5.0];
    }
    let joined = args.join(" ");
    let cleaned = joined
        .trim_start_matches('[')
        .trim_end_matches(']')
        .replace(',', " ");
    let vals: Vec<f64> = cleaned
        .split_whitespace()
        .filter_map(|s| s.parse().ok())
        .collect();
    match vals.len() {
        0 => [10.0, 10.0, 5.0],
        1 => [vals[0], vals[0], vals[0]],
        2 => [vals[0], vals[1], vals[0]],
        _ => [vals[0], vals[1], vals[2]],
    }
}

/// Derive a side-output path by inserting a suffix before the `.nii` extension.
fn derive_path(base: &str, suffix: &str) -> String {
    if let Some(stripped) = base.strip_suffix(".nii.gz") {
        format!("{}_{}.nii.gz", stripped, suffix)
    } else if let Some(stripped) = base.strip_suffix(".nii") {
        format!("{}_{}.nii", stripped, suffix)
    } else {
        format!("{}_{}.nii", base, suffix)
    }
}
