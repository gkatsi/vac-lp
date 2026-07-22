use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use vac_api_fuzz::{
    ApiProgram, Derived, ExecuteConfig, ExecutionFailure, GenerateConfig, check_determinism,
    derive, execute, generate, is_finding, minimize_failure, mutate,
};

struct Options {
    seed: u64,
    runs: u64,
    generate: GenerateConfig,
    artifacts: PathBuf,
    failures: PathBuf,
    veripb: PathBuf,
    keep_successes: bool,
    minimize: Option<PathBuf>,
    seed_trace: Option<PathBuf>,
    tolerate: Vec<String>,
    /// Alternative histories to run per generated program.
    histories: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            seed: 0,
            runs: 1,
            generate: GenerateConfig::default(),
            artifacts: PathBuf::from("target/api-fuzz"),
            failures: PathBuf::from("instances/incremental-fixtures"),
            veripb: PathBuf::from("veripb"),
            keep_successes: false,
            minimize: None,
            seed_trace: None,
            tolerate: Vec::new(),
            histories: 3,
        }
    }
}

fn main() {
    let options = parse_args().unwrap_or_else(|error| {
        eprintln!("{error}");
        usage();
        std::process::exit(2);
    });
    std::fs::create_dir_all(&options.artifacts).unwrap_or_else(|error| {
        fail(&format!("{}: {error}", options.artifacts.display()));
    });
    std::fs::create_dir_all(&options.failures).unwrap_or_else(|error| {
        fail(&format!("{}: {error}", options.failures.display()));
    });
    if let Some(path) = &options.minimize {
        minimize(path, &options);
    }
    let seed_program = options
        .seed_trace
        .as_ref()
        .map(|path| ApiProgram::read(path).unwrap_or_else(|error| fail(&error)));

    let config = ExecuteConfig::new(&options.veripb).tolerating(options.tolerate.clone());
    let mut campaign = Campaign::default();
    for offset in 0..options.runs {
        let seed = options.seed.wrapping_add(offset);
        let program = seed_program.as_ref().map_or_else(
            || generate(seed, options.generate),
            |program| mutate(program, seed),
        );
        campaign.run(&program, seed, None, &options, &config);
        // Each alternative history is a separate execution reaching the same
        // caller-visible model, or an equivalent one, by another route. It is
        // validated against the same oracles and never compared with the
        // program it came from.
        for history in histories(&program, seed, options.histories) {
            campaign.run(
                &history.program,
                seed,
                Some(history.name),
                &options,
                &config,
            );
        }
    }
    campaign.report(options.runs);
    if campaign.failures != 0 {
        std::process::exit(1);
    }
}

/// Which alternative histories this seed runs. Every program derives the same
/// set in the same order; rotating the start by the seed spreads the
/// transformations across a campaign while keeping one seed's choice
/// reproducible on its own.
fn histories(program: &ApiProgram, seed: u64, limit: usize) -> Vec<Derived> {
    let mut derived = derive(program);
    if limit == 0 || derived.is_empty() {
        return Vec::new();
    }
    if limit < derived.len() {
        let start = (seed % derived.len() as u64) as usize;
        derived.rotate_left(start);
        derived.truncate(limit);
    }
    derived
}

/// Running totals over every program a campaign executes, base and derived
/// alike.
#[derive(Default)]
struct Campaign {
    programs: u64,
    checkpoints: usize,
    proofs: usize,
    failures: u64,
    tolerated: BTreeMap<String, u64>,
    seen_fingerprints: HashSet<String>,
}

impl Campaign {
    /// Execute one program, preserving and shrinking a failure it exposes.
    /// `history` names the transformation that derived it, if any: a failure is
    /// reported and preserved under that name, since the derived program, not
    /// the one it came from, is what reproduces it.
    fn run(
        &mut self,
        program: &ApiProgram,
        seed: u64,
        history: Option<&str>,
        options: &Options,
        config: &ExecuteConfig,
    ) {
        self.programs += 1;
        let label = history.map_or_else(
            || format!("seed-{seed}"),
            |name| format!("seed-{seed}-{name}"),
        );
        let artifact = options.artifacts.join(format!("{label}.ndjson"));
        match execute(program, &artifact, config) {
            Ok(report) => {
                self.checkpoints += report.checkpoints.len();
                self.proofs += usize::from(report.proof.is_some());
                for failure in &report.tolerated {
                    *self.tolerated.entry(failure.fingerprint()).or_default() += 1;
                }
                // A history that passed its oracles owes one more property:
                // running it again reproduces it exactly.
                if let Err(error) = check_determinism(program, config) {
                    self.preserve(&error, &label, program, &artifact, options);
                    return;
                }
                if !options.keep_successes {
                    std::fs::remove_file(&artifact).unwrap_or_else(|error| {
                        fail(&format!("{}: {error}", artifact.display()));
                    });
                }
            }
            Err(error) => self.preserve(&error, &label, program, &artifact, options),
        }
    }

    /// Report a failure and keep a trace that reproduces it, shrunk when the
    /// minimizer can.
    fn preserve(
        &mut self,
        error: &ExecutionFailure,
        label: &str,
        program: &ApiProgram,
        artifact: &Path,
        options: &Options,
    ) {
        // A non-finding means the generator emitted an off-contract or
        // malformed program — a generator bug, not a solver bug. Surface it, but
        // do not count it as a finding or minimize it (there is nothing to
        // shrink toward).
        if !is_finding(error.kind) {
            eprintln!("generator produced a non-finding ({error}); not preserved");
            return;
        }
        self.failures += 1;
        eprintln!("{label}: {error}");
        if !self.seen_fingerprints.insert(error.fingerprint()) {
            eprintln!("duplicate fingerprint; not preserved");
            return;
        }
        let kind = error.kind.to_ascii_lowercase().replace('_', "-");
        let fixture = options.failures.join(format!("{kind}-{label}.ndjson"));
        match minimize_failure(program, error.kind, &options.veripb) {
            Ok(minimized) => minimized
                .write_ndjson(&fixture)
                .unwrap_or_else(|write_error| {
                    fail(&format!("{}: {write_error}", fixture.display()));
                }),
            Err(_) => {
                std::fs::copy(artifact, &fixture).unwrap_or_else(|copy_error| {
                    fail(&format!(
                        "failed to preserve {} as {}: {copy_error}",
                        artifact.display(),
                        fixture.display()
                    ));
                });
            }
        }
        eprintln!("preserved {}", fixture.display());
    }

    fn report(&self, runs: u64) {
        for (fingerprint, count) in &self.tolerated {
            println!("tolerated {count} occurrence(s) of {fingerprint}");
        }
        println!(
            "completed {} run(s) over {} program(s), checked {} solve checkpoint(s) \
             and {} proof(s), found {} failure(s)",
            runs, self.programs, self.checkpoints, self.proofs, self.failures
        );
    }
}

fn parse_args() -> Result<Options, String> {
    let mut options = Options::default();
    let mut args = std::env::args_os().skip(1);
    while let Some(argument) = args.next() {
        match argument.to_str() {
            Some("--seed") => options.seed = value(&mut args, "--seed")?,
            Some("--runs") => options.runs = value(&mut args, "--runs")?,
            Some("--max-vars") => options.generate.max_variables = value(&mut args, "--max-vars")?,
            Some("--max-actions") => {
                options.generate.max_actions = value(&mut args, "--max-actions")?
            }
            Some("--budget") => options.generate.budget = value(&mut args, "--budget")?,
            Some("--artifacts") => options.artifacts = path_value(&mut args, "--artifacts")?,
            Some("--failures") => options.failures = path_value(&mut args, "--failures")?,
            Some("--veripb") => options.veripb = path_value(&mut args, "--veripb")?,
            Some("--keep-successes") => options.keep_successes = true,
            Some("--minimize") => options.minimize = Some(path_value(&mut args, "--minimize")?),
            Some("--seed-trace") => {
                options.seed_trace = Some(path_value(&mut args, "--seed-trace")?)
            }
            Some("--tolerate") => options.tolerate.push(value(&mut args, "--tolerate")?),
            Some("--histories") => options.histories = value(&mut args, "--histories")?,
            Some("--help" | "-h") => {
                usage();
                std::process::exit(0);
            }
            _ => return Err(format!("unknown argument {}", argument.to_string_lossy())),
        }
    }
    if options.runs == 0 {
        return Err("--runs must be positive".to_owned());
    }
    if options.generate.max_variables < 2 {
        return Err("--max-vars must be at least 2".to_owned());
    }
    if options.generate.max_actions < 4 {
        return Err("--max-actions must be at least 4".to_owned());
    }
    Ok(options)
}

fn value<T: std::str::FromStr>(
    args: &mut impl Iterator<Item = OsString>,
    option: &str,
) -> Result<T, String> {
    let value = args
        .next()
        .ok_or_else(|| format!("missing value for {option}"))?;
    value
        .to_str()
        .ok_or_else(|| format!("non-UTF-8 value for {option}"))?
        .parse()
        .map_err(|_| format!("invalid value for {option}"))
}

fn path_value(args: &mut impl Iterator<Item = OsString>, option: &str) -> Result<PathBuf, String> {
    args.next()
        .map(PathBuf::from)
        .ok_or_else(|| format!("missing value for {option}"))
}

fn usage() {
    eprintln!(
        "usage: vac-api-fuzz [--seed N] [--runs N] [--max-vars N] [--max-actions N]\n\
         \x20                    [--budget N] [--veripb PATH] [--artifacts DIR]\n\
         \x20                    [--failures DIR] [--keep-successes] [--seed-trace TRACE]\n\
         \x20                    [--tolerate KIND]... [--histories N]\n\
         \x20      vac-api-fuzz --minimize TRACE.ndjson [--veripb PATH]"
    );
}

fn fail(message: &str) -> ! {
    eprintln!("{message}");
    std::process::exit(1);
}

/// Sibling of `path` with a `.min` stem suffix, e.g.
/// `finding.ndjson` -> `finding.min.ndjson`. Numbered if that name is taken, so
/// repeated runs never overwrite an earlier result either.
fn minimized_path(path: &Path) -> PathBuf {
    let stem = path.file_stem().map_or_else(
        || "trace".to_owned(),
        |stem| stem.to_string_lossy().into_owned(),
    );
    let extension = path.extension().map_or_else(
        || "ndjson".to_owned(),
        |ext| ext.to_string_lossy().into_owned(),
    );
    let directory = path.parent().unwrap_or(Path::new("."));
    let candidate = directory.join(format!("{stem}.min.{extension}"));
    if !candidate.exists() {
        return candidate;
    }
    for index in 2.. {
        let candidate = directory.join(format!("{stem}.min{index}.{extension}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("an unused name exists")
}

fn minimize(path: &PathBuf, options: &Options) -> ! {
    let program = ApiProgram::read(path).unwrap_or_else(|error| fail(&error));
    let probe = options.artifacts.join("minimize-probe.ndjson");
    let failure = execute(&program, &probe, &ExecuteConfig::new(&options.veripb))
        .err()
        .unwrap_or_else(|| fail("the supplied trace does not fail"));
    if !is_finding(failure.kind) {
        fail(&format!(
            "the supplied trace is not a reproducible finding: it fails as {} \
             ({}). This is a property of the input, not a solver bug — often a \
             capture (with observations) rather than an action-only program. \
             Nothing to minimize.",
            failure.kind, failure.message
        ));
    }
    let minimized = minimize_failure(&program, failure.kind, &options.veripb)
        .unwrap_or_else(|error| fail(&error.to_string()));
    // Never in place: the input is usually a committed fixture, and a shrunk
    // trace is a new artifact rather than a correction of that one.
    let output = minimized_path(path);
    minimized
        .write_ndjson(&output)
        .unwrap_or_else(|error| fail(&format!("{}: {error}", output.display())));
    println!(
        "minimized {} from {} to {} action(s), preserving {}; wrote {}",
        path.display(),
        program.actions().len(),
        minimized.actions().len(),
        failure.kind,
        output.display()
    );
    std::process::exit(0);
}
