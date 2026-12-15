use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use vac_api_fuzz::{
    ApiProgram, Coverage, DEFAULT_TIMEOUT, Derived, ExecuteConfig, ExecutionFailure, FfiOutcome,
    GenerateConfig, Isolated, Reproducer, backend, check_determinism, check_ffi_contract,
    completed_trace, derive, execute, generate, generate_from_bytes, is_finding,
    minimize_failure_with, mutate, other_backend, program_is_valid, replay_command, run_isolated,
};

struct Options {
    seed: u64,
    runs: u64,
    /// Stop generating new programs once this many seconds of wall clock have
    /// passed, whatever `runs` remain. A scheduled soak sets this so it exits
    /// cleanly under the runner's job-timeout ceiling rather than being killed.
    max_seconds: Option<u64>,
    generate: GenerateConfig,
    artifacts: PathBuf,
    failures: PathBuf,
    keep_successes: bool,
    minimize: Option<PathBuf>,
    seed_trace: Option<PathBuf>,
    seed_dir: Option<PathBuf>,
    tolerate: Vec<String>,
    /// Alternative histories to run per generated program.
    histories: usize,
    /// Execute one trace and report the outcome, instead of running a campaign.
    replay: Option<PathBuf>,
    /// A sibling binary built against the other scalar backend, used to replay
    /// every minimized finding. `None` falls back to discovery.
    other_backend: Option<PathBuf>,
    /// A libFuzzer corpus of raw byte strings to decode and run, instead of
    /// generating programs from seeds.
    corpus_dir: Option<PathBuf>,
    /// Run every program in a child process rather than in this one.
    isolate: bool,
    /// Also run every program through a binary built for the other backend.
    both_backends: bool,
    /// How long a child may run before it is killed and reported as a timeout.
    timeout: Duration,
    /// The C++/FFI program driver. When set, every FFI-comparable program is
    /// also driven through the bridge and its caller-visible observations are
    /// checked against a native reference run of the same history.
    ffi_driver: Option<PathBuf>,
    /// Print the full `class -> action` transition matrix at the end, not just
    /// the one-line coverage summary.
    coverage_detail: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            seed: 0,
            runs: 1,
            max_seconds: None,
            generate: GenerateConfig::default(),
            artifacts: PathBuf::from("target/api-fuzz"),
            failures: PathBuf::from("instances/incremental-fixtures"),
            keep_successes: false,
            minimize: None,
            seed_trace: None,
            seed_dir: None,
            tolerate: Vec::new(),
            histories: 3,
            replay: None,
            other_backend: None,
            corpus_dir: None,
            isolate: false,
            both_backends: false,
            timeout: DEFAULT_TIMEOUT,
            ffi_driver: None,
            coverage_detail: false,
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
    if let Some(path) = &options.replay {
        replay(path, &options);
    }
    if let Some(path) = &options.minimize {
        minimize(path, &options);
    }
    let config = ExecuteConfig::new().tolerating(options.tolerate.clone());
    if let Some(directory) = &options.corpus_dir {
        validate_corpus(directory, &options, &config);
    }
    let seed_programs = seed_corpus(&options);

    let deadline = options
        .max_seconds
        .map(|seconds| std::time::Instant::now() + Duration::from_secs(seconds));
    let mut campaign = Campaign::default();
    let mut completed = 0;
    for offset in 0..options.runs {
        // A wall-clock stop, so a scheduled soak ends itself cleanly under the
        // runner's ceiling. It is checked between programs — never mid-program —
        // so every run the campaign reports is a whole one.
        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            println!(
                "reached the {}s wall clock after {completed} run(s)",
                options.max_seconds.unwrap()
            );
            break;
        }
        let seed = options.seed.wrapping_add(offset);
        let program = if seed_programs.is_empty() {
            generate(seed, options.generate)
        } else {
            // Draw from the corpus in turn, so a run of N covers every seed
            // trace rather than mutating one of them N times.
            mutate(
                &seed_programs[(seed % seed_programs.len() as u64) as usize],
                seed,
            )
        };
        campaign.run_with_histories(&program, &format!("seed-{seed}"), seed, &options, &config);
        completed += 1;
    }
    campaign.report(completed, options.coverage_detail);
    if campaign.failures != 0 {
        std::process::exit(1);
    }
}

/// Whether a file in a seed directory is a trace: NDJSON or a JSON document.
/// A `.observations.json` sibling is excluded. It records what one backend
/// reported for the fixture beside it, and as a program it would hold the other
/// backend to those numbers.
fn is_trace_file(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    (name.ends_with(".ndjson") || name.ends_with(".json")) && !name.ends_with(".observations.json")
}

/// The programs a campaign mutates instead of generating, from `--seed-trace`,
/// `--seed-dir`, or both. Empty when neither was given, which is the generated
/// campaign.
///
/// A directory is read for what it holds rather than for what it should hold: a
/// committed corpus also carries other formats and programs whose preconditions
/// no longer hold, and neither is a reason to refuse to start. Observations are
/// no obstacle — a client capture seeds like anything else, and what it
/// recorded is checked as it runs. A named `--seed-trace` is a direct
/// instruction, so a bad one is an error instead.
fn seed_corpus(options: &Options) -> Vec<ApiProgram> {
    let mut corpus = Vec::new();
    if let Some(path) = &options.seed_trace {
        corpus.push(ApiProgram::read(path).unwrap_or_else(|error| fail(&error)));
    }
    let Some(directory) = &options.seed_dir else {
        return corpus;
    };
    let mut paths: Vec<_> = std::fs::read_dir(directory)
        .unwrap_or_else(|error| fail(&format!("{}: {error}", directory.display())))
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| is_trace_file(path))
        .collect();
    paths.sort();
    let mut skipped = 0usize;
    for path in paths {
        match ApiProgram::read(&path) {
            Ok(program) if program_is_valid(program.actions()) => {
                corpus.push(program.collecting_certificates());
            }
            _ => skipped += 1,
        }
    }
    println!(
        "seeded from {} trace(s) in {}{}",
        corpus.len(),
        directory.display(),
        if skipped == 0 {
            String::new()
        } else {
            format!(" ({skipped} skipped as not replayable programs)")
        }
    );
    corpus
}

/// Re-run a libFuzzer corpus under the oracles the coverage-guided target is
/// too hot to afford.
///
/// The target keeps a byte string whenever it reaches new coverage, decoding it
/// with the shared generator and checking only what is cheap and in-process.
/// Here the same bytes decode to the same programs and get the full treatment:
/// VeriPB, the determinism oracle, alternative histories, and minimization of
/// anything that fails. This is the second stage §10.2 asks for, and it runs on
/// stable — a corpus is bytes, so reading it needs none of the fuzzer's
/// toolchain.
fn validate_corpus(directory: &Path, options: &Options, config: &ExecuteConfig) -> ! {
    let mut entries: Vec<_> = std::fs::read_dir(directory)
        .unwrap_or_else(|error| fail(&format!("{}: {error}", directory.display())))
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_file())
        .collect();
    entries.sort();
    if entries.is_empty() {
        fail(&format!("{}: no corpus entries", directory.display()));
    }
    let mut campaign = Campaign::default();
    for (index, entry) in entries.iter().enumerate() {
        let bytes = std::fs::read(entry)
            .unwrap_or_else(|error| fail(&format!("{}: {error}", entry.display())));
        let name = entry.file_name().map_or_else(
            || format!("entry-{index}"),
            |name| name.to_string_lossy().into_owned(),
        );
        let program = generate_from_bytes(&bytes, options.generate);
        campaign.run_with_histories(
            &program,
            &format!("corpus-{name}"),
            index as u64,
            options,
            config,
        );
    }
    campaign.report(entries.len() as u64, options.coverage_detail);
    std::process::exit(i32::from(campaign.failures != 0));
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

/// A failure a campaign is about to report, however it was classified.
///
/// The in-process executor hands back an `ExecutionFailure`; a child process
/// hands back a line of text. Both reduce to a kind and a message, which is all
/// preservation, deduplication, and minimization need — so the campaign holds
/// this rather than either.
struct Finding {
    kind: String,
    message: String,
}

impl Finding {
    fn from(failure: &ExecutionFailure) -> Self {
        Self {
            kind: failure.kind.to_owned(),
            message: failure.to_string(),
        }
    }

    fn from_isolated(outcome: &Isolated) -> Self {
        Self {
            kind: outcome.kind().to_owned(),
            message: outcome.message(),
        }
    }

    fn fingerprint(&self) -> String {
        vac_api_fuzz::execute::fingerprint(&self.kind, &self.message)
    }
}

impl std::fmt::Display for Finding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

/// How the minimizer should run its trials: the way the failure was found. A
/// failure that killed or hung a child process would take an in-process
/// minimizer down with it on the first trial that still reproduced.
fn reproducer(options: &Options) -> Reproducer {
    if !options.isolate {
        return Reproducer::InProcess;
    }
    match std::env::current_exe() {
        Ok(binary) => Reproducer::Isolated {
            binary,
            timeout: options.timeout,
        },
        Err(_) => Reproducer::InProcess,
    }
}

/// Running totals over every program a campaign executes, base and derived
/// alike.
#[derive(Default)]
struct Campaign {
    programs: u64,
    checkpoints: usize,
    proofs: usize,
    /// Streamed proofs checked, and the solves they covered.
    streamed_proofs: usize,
    streamed_solves: usize,
    failures: u64,
    /// Programs whose caller-visible observations the FFI interface reproduced.
    ffi_matched: u64,
    tolerated: BTreeMap<String, u64>,
    seen_fingerprints: HashSet<String>,
    /// Which actions and state transitions the campaign has generated, tracked
    /// separately from source-code coverage (docs/FUZZING.md §12 stage 5).
    coverage: Coverage,
}

impl Campaign {
    /// Execute one program and then the alternative histories that reach the
    /// same caller-visible model, or an equivalent one, by another route. Each
    /// is validated against the same oracles and never compared with the program
    /// it came from. `rotation` picks which transformations this program gets.
    fn run_with_histories(
        &mut self,
        program: &ApiProgram,
        label: &str,
        rotation: u64,
        options: &Options,
        config: &ExecuteConfig,
    ) {
        self.run(program, label, options, config);
        for history in histories(program, rotation, options.histories) {
            // A failure is reported and preserved under the transformation's
            // name, since the derived program, not the one it came from, is what
            // reproduces it.
            let derived = format!("{label}-{}", history.name);
            self.run(&history.program, &derived, options, config);
        }
    }

    /// Execute one program, preserving and shrinking a failure it exposes.
    fn run(
        &mut self,
        program: &ApiProgram,
        label: &str,
        options: &Options,
        config: &ExecuteConfig,
    ) {
        self.programs += 1;
        // Record what the state machine exercised before running it, so the
        // coverage report reflects every program the campaign generated,
        // whatever its oracles then made of it.
        self.coverage.observe(program);
        let artifact = options.artifacts.join(format!("{label}.ndjson"));
        if options.isolate {
            self.run_in_child(program, label, &artifact, options);
        } else {
            self.run_here(program, label, &artifact, options, config);
        }
        self.run_on_other_backend(program, label, &artifact, options);
        self.run_ffi_check(program, label, &artifact, options);
    }

    /// Drive an FFI-comparable program through the C++ bridge and require its
    /// caller-visible observations to match a native reference run of the same
    /// history (§3.2, §10.3). A divergence is a boundary defect; a program the
    /// bridge cannot represent with equivalent semantics is skipped.
    fn run_ffi_check(
        &mut self,
        program: &ApiProgram,
        label: &str,
        artifact: &Path,
        options: &Options,
    ) {
        let Some(driver) = &options.ffi_driver else {
            return;
        };
        let outcome =
            check_ffi_contract(program, driver, options.timeout).unwrap_or_else(|error| {
                fail(&format!(
                    "cannot run FFI driver {}: {error}",
                    driver.display()
                ));
            });
        match &outcome {
            FfiOutcome::NotApplicable => {}
            FfiOutcome::Matched { .. } => self.ffi_matched += 1,
            _ => {
                if let Some((kind, message)) = outcome.finding() {
                    // An earlier passing oracle may have discarded the artifact,
                    // so restore it before preserving: `preserve` copies it if
                    // the minimizer cannot reproduce the finding to shrink it.
                    program.write_ndjson(artifact).unwrap_or_else(|error| {
                        fail(&format!("{}: {error}", artifact.display()));
                    });
                    self.preserve(
                        &Finding {
                            kind: kind.to_owned(),
                            message,
                        },
                        &format!("{label}-ffi"),
                        program,
                        artifact,
                        options,
                        &Reproducer::Ffi {
                            driver: driver.clone(),
                            timeout: options.timeout,
                        },
                    );
                }
            }
        }
    }

    fn run_here(
        &mut self,
        program: &ApiProgram,
        label: &str,
        artifact: &Path,
        options: &Options,
        config: &ExecuteConfig,
    ) {
        match execute(program, artifact, config) {
            Ok(report) => {
                self.checkpoints += report.checkpoints.len();
                self.proofs += report.proofs();
                if report.streamed_solves > 0 {
                    self.streamed_proofs += 1;
                    self.streamed_solves += report.streamed_solves;
                }
                for failure in &report.tolerated {
                    *self.tolerated.entry(failure.fingerprint()).or_default() += 1;
                }
                // A history that passed its oracles owes one more property:
                // running it again reproduces it exactly.
                if let Err(error) = check_determinism(program, config) {
                    self.preserve(
                        &Finding::from(&error),
                        label,
                        program,
                        artifact,
                        options,
                        &reproducer(options),
                    );
                    return;
                }
                if !options.both_backends {
                    self.discard_artifact(artifact, options);
                }
            }
            Err(error) => self.preserve(
                &Finding::from(&error),
                label,
                program,
                artifact,
                options,
                &reproducer(options),
            ),
        }
    }

    /// Run the same program through a binary built for the other scalar
    /// backend, and report what *it* made of it.
    ///
    /// Each execution is validated on its own (§5.5): both backends are exact,
    /// and they round, block and stop in different places, so a difference
    /// between them is not itself a failure. What this buys is coverage — the
    /// arithmetic that blocks a step on one backend is not the arithmetic that
    /// blocks it on the other — at one child process per program.
    fn run_on_other_backend(
        &mut self,
        program: &ApiProgram,
        label: &str,
        artifact: &Path,
        options: &Options,
    ) {
        if !options.both_backends {
            return;
        }
        let Some(binary) = other_backend_binary(options) else {
            fail(&format!(
                "--both-backends needs a binary built for the {} backend; pass \
                 --other-backend, or build the sibling described in docs/FUZZING.md §9.5",
                other_backend()
            ));
        };
        program.write_ndjson(artifact).unwrap_or_else(|error| {
            fail(&format!("{}: {error}", artifact.display()));
        });
        self.programs += 1;
        let command = replay_command(&binary, artifact, &options.artifacts, &options.tolerate);
        let outcome = run_isolated(command, options.timeout)
            .unwrap_or_else(|error| fail(&format!("cannot run {}: {error}", binary.display())));
        // A fixture is named for the backend that found it, since that is the
        // binary the trace has to be replayed under to see it again.
        let label = format!("{label}-{}", other_backend());
        match &outcome {
            Isolated::Passed {
                checkpoints,
                proofs,
            } => {
                self.checkpoints += checkpoints;
                self.proofs += proofs;
                self.discard_artifact(artifact, options);
            }
            // Shrunk by the binary that found it: a trial that reproduces on
            // this backend says nothing about a failure that only the other one
            // reaches.
            failure => self.preserve(
                &Finding::from_isolated(failure),
                &label,
                program,
                artifact,
                options,
                &Reproducer::Isolated {
                    binary,
                    timeout: options.timeout,
                },
            ),
        }
    }

    fn discard_artifact(&self, artifact: &Path, options: &Options) {
        if options.keep_successes || !artifact.exists() {
            return;
        }
        std::fs::remove_file(artifact).unwrap_or_else(|error| {
            fail(&format!("{}: {error}", artifact.display()));
        });
    }

    /// Execute one program in a child process, under a wall clock.
    ///
    /// This costs a spawn and a re-read per program, and gives up the tolerated
    /// -failure accounting the in-process path collects, in exchange for the
    /// three outcomes that path cannot report at all: a fatal signal, an
    /// aborting assertion, and a run that never returns.
    fn run_in_child(
        &mut self,
        program: &ApiProgram,
        label: &str,
        artifact: &Path,
        options: &Options,
    ) {
        program.write_ndjson(artifact).unwrap_or_else(|error| {
            fail(&format!("{}: {error}", artifact.display()));
        });
        let binary = std::env::current_exe()
            .unwrap_or_else(|error| fail(&format!("cannot find this executable: {error}")));
        let command = replay_command(&binary, artifact, &options.artifacts, &options.tolerate);
        let outcome = run_isolated(command, options.timeout)
            .unwrap_or_else(|error| fail(&format!("cannot run {}: {error}", binary.display())));
        match &outcome {
            Isolated::Passed {
                checkpoints,
                proofs,
            } => {
                self.checkpoints += checkpoints;
                self.proofs += proofs;
                if !options.both_backends {
                    self.discard_artifact(artifact, options);
                }
            }
            failure => self.preserve(
                &Finding::from_isolated(failure),
                label,
                program,
                artifact,
                options,
                &reproducer(options),
            ),
        }
    }

    /// Report a failure and keep a trace that reproduces it, shrunk when the
    /// minimizer can.
    fn preserve(
        &mut self,
        error: &Finding,
        label: &str,
        program: &ApiProgram,
        artifact: &Path,
        options: &Options,
        reproducer: &Reproducer,
    ) {
        // A non-finding means the generator emitted an off-contract or
        // malformed program — a generator bug, not a solver bug. Surface it, but
        // do not count it as a finding or minimize it (there is nothing to
        // shrink toward).
        if !is_finding(&error.kind) {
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
        let preserved = match minimize_failure_with(program, &error.kind, reproducer) {
            Ok(minimized) => {
                minimized
                    .write_ndjson(&fixture)
                    .unwrap_or_else(|write_error| {
                        fail(&format!("{}: {write_error}", fixture.display()));
                    });
                Some(minimized)
            }
            Err(_) => {
                std::fs::copy(artifact, &fixture).unwrap_or_else(|copy_error| {
                    fail(&format!(
                        "failed to preserve {} as {}: {copy_error}",
                        artifact.display(),
                        fixture.display()
                    ));
                });
                ApiProgram::read(&fixture).ok()
            }
        };
        if let Some(preserved) = &preserved {
            write_observations(preserved, &fixture, options);
        }
        eprintln!(
            "preserved {} ({})",
            fixture.display(),
            cross_backend_verdict(&fixture, &error.kind, options)
        );
    }

    fn report(&self, runs: u64, coverage_detail: bool) {
        for (fingerprint, count) in &self.tolerated {
            println!("tolerated {count} occurrence(s) of {fingerprint}");
        }
        if self.ffi_matched != 0 {
            println!(
                "cross-checked {} program(s) through the C++/FFI interface",
                self.ffi_matched
            );
        }
        println!("{}", self.coverage.summary());
        if coverage_detail {
            for line in self.coverage.transition_lines() {
                println!("  {line}");
            }
        }
        println!(
            "completed {} run(s) over {} program(s), checked {} solve checkpoint(s) \
             and {} proof(s), {} streamed proof(s) over {} solve(s), found {} failure(s)",
            runs,
            self.programs,
            self.checkpoints,
            self.proofs,
            self.streamed_proofs,
            self.streamed_solves,
            self.failures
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
            Some("--max-seconds") => options.max_seconds = Some(value(&mut args, "--max-seconds")?),
            Some("--max-vars") => options.generate.max_variables = value(&mut args, "--max-vars")?,
            Some("--max-actions") => {
                options.generate.max_actions = value(&mut args, "--max-actions")?
            }
            Some("--budget") => options.generate.budget = value(&mut args, "--budget")?,
            Some("--artifacts") => options.artifacts = path_value(&mut args, "--artifacts")?,
            Some("--failures") => options.failures = path_value(&mut args, "--failures")?,
            Some("--keep-successes") => options.keep_successes = true,
            Some("--minimize") => options.minimize = Some(path_value(&mut args, "--minimize")?),
            Some("--seed-trace") => {
                options.seed_trace = Some(path_value(&mut args, "--seed-trace")?)
            }
            Some("--tolerate") => options.tolerate.push(value(&mut args, "--tolerate")?),
            Some("--histories") => options.histories = value(&mut args, "--histories")?,
            Some("--seed-dir") => options.seed_dir = Some(path_value(&mut args, "--seed-dir")?),
            Some("--replay") => options.replay = Some(path_value(&mut args, "--replay")?),
            Some("--corpus-dir") => {
                options.corpus_dir = Some(path_value(&mut args, "--corpus-dir")?)
            }
            Some("--isolate") => options.isolate = true,
            Some("--both-backends") => options.both_backends = true,
            Some("--timeout") => {
                options.timeout = Duration::from_secs(value(&mut args, "--timeout")?)
            }
            Some("--other-backend") => {
                options.other_backend = Some(path_value(&mut args, "--other-backend")?)
            }
            Some("--ffi-driver") => {
                options.ffi_driver = Some(path_value(&mut args, "--ffi-driver")?)
            }
            Some("--coverage") => options.coverage_detail = true,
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
        "usage: vac-api-fuzz [--seed N] [--runs N] [--max-seconds N]\n\
         \x20                    [--max-vars N] [--max-actions N]\n\
         \x20                    [--budget N] [--artifacts DIR]\n\
         \x20                    [--failures DIR] [--keep-successes] [--seed-trace TRACE]\n\
         \x20                    [--seed-dir DIR]\n\
         \x20                    [--tolerate KIND]... [--histories N]\n\
         \x20                    [--other-backend BINARY] [--isolate] [--timeout SECS]\n\
         \x20                    [--both-backends] [--ffi-driver BINARY] [--coverage]\n\
         \x20      vac-api-fuzz --corpus-dir DIR [--failures DIR]\n\
         \x20      vac-api-fuzz --minimize TRACE.ndjson\n\
         \x20                                          [--other-backend BINARY]\n\
         \x20      vac-api-fuzz --replay TRACE.ndjson\n\
         \n\
         This binary is built against the {} backend. Every minimized finding is\n\
         replayed against the other one, using --other-backend or a sibling of\n\
         this executable named vac-api-fuzz-{}.",
        backend(),
        other_backend()
    );
}

fn fail(message: &str) -> ! {
    eprintln!("{message}");
    std::process::exit(1);
}

/// Sibling of a fixture holding the trace as it actually ran: the same actions,
/// with the solve observations regenerated for the *shrunk* program, indented
/// so it can be read.
///
/// It sits beside the fixture rather than in it because the two answer different
/// questions. A fixture is an input, and stays action-only so it replays under
/// either backend; observations record one backend's bounds, ticks and fixing
/// order, which is what a reader wants and exactly what a portable input must
/// not assert.
fn observations_path(fixture: &Path) -> PathBuf {
    let stem = fixture.file_stem().map_or_else(
        || "trace".to_owned(),
        |stem| stem.to_string_lossy().into_owned(),
    );
    fixture.with_file_name(format!("{stem}.observations.json"))
}

fn write_observations(program: &ApiProgram, fixture: &Path, options: &Options) {
    let config = ExecuteConfig::new().tolerating(options.tolerate.clone());
    let path = observations_path(fixture);
    completed_trace(program, &config)
        .write_json(&path)
        .unwrap_or_else(|error| fail(&format!("{}: {error}", path.display())));
}

/// `message` with its line breaks folded into spaces. A verdict is read as the
/// last line of the child's output, and a multi-line message (VeriPB's errors
/// carry a "Caused by:" paragraph) would leave only its tail there, so the parent
/// could not read the verdict at all.
fn one_line(message: &str) -> String {
    message
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Execute one trace and report what it did, in a single line another process
/// can parse. This is how a binary built against one backend asks a binary
/// built against the other what a trace does there.
fn replay(path: &Path, options: &Options) -> ! {
    let program = ApiProgram::read(path).unwrap_or_else(|error| fail(&error));
    let probe = options.artifacts.join("replay-probe.ndjson");
    let config = ExecuteConfig::new().tolerating(options.tolerate.clone());
    let report = match execute(&program, &probe, &config) {
        Ok(report) => report,
        Err(failure) => {
            println!(
                "{}: fail {}: {}",
                backend(),
                failure.kind,
                one_line(&failure.message)
            );
            std::process::exit(1)
        }
    };
    // A program that passed owes one more property, and a caller that ran this
    // in a child cannot check it for itself.
    if let Err(failure) = check_determinism(&program, &config) {
        println!(
            "{}: fail {}: {}",
            backend(),
            failure.kind,
            one_line(&failure.message)
        );
        std::process::exit(1)
    }
    // The counts are how an isolating parent reports what was checked on its
    // behalf; a reader can ignore everything after "pass".
    println!(
        "{}: pass checkpoints={} proofs={}",
        backend(),
        report.checkpoints.len(),
        report.proofs()
    );
    std::process::exit(0)
}

/// The binary to replay findings against, built for the other scalar backend.
///
/// Discovery looks for a sibling of this executable named for that backend,
/// which is what the documented build produces. Absence is normal — one backend
/// alone is a perfectly good campaign — so it is reported once and not treated
/// as an error.
fn other_backend_binary(options: &Options) -> Option<PathBuf> {
    if let Some(path) = &options.other_backend {
        if !path.exists() {
            fail(&format!("{}: no such binary", path.display()));
        }
        return Some(path.clone());
    }
    let executable = std::env::current_exe().ok()?;
    let sibling = executable
        .parent()?
        .join(format!("vac-api-fuzz-{}", other_backend()));
    sibling.exists().then_some(sibling)
}

/// What the other backend makes of a trace this one found a failure in.
///
/// Both backends are exact, so a bound one reports is as valid as the other's —
/// but they round, block, and stop in different places, and a finding that
/// reproduces on only one of them is a different kind of finding from one that
/// reproduces on both. Reading that off a fixture by hand is easy to get
/// backwards, so the minimizer asks.
fn cross_backend_verdict(fixture: &Path, kind: &str, options: &Options) -> String {
    let Some(binary) = other_backend_binary(options) else {
        return format!("not replayed on {}: no sibling binary", other_backend());
    };
    let mut command = std::process::Command::new(&binary);
    command
        .arg("--replay")
        .arg(fixture)
        .arg("--artifacts")
        .arg(&options.artifacts);
    for kind in &options.tolerate {
        command.arg("--tolerate").arg(kind);
    }
    match command.output() {
        Err(error) => format!("could not run {}: {error}", binary.display()),
        Ok(output) => {
            let reported = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            summarize_replay(&reported, kind)
        }
    }
}

/// Read one `--replay` line back as a verdict about `kind`, the failure the
/// running backend found. The line is this binary's own output format, so an
/// unrecognized one is passed through rather than guessed at.
fn summarize_replay(reported: &str, kind: &str) -> String {
    let other = other_backend();
    let Some(body) = reported.strip_prefix(&format!("{other}: ")) else {
        return if reported.is_empty() {
            format!("{other} reported nothing")
        } else {
            reported.to_owned()
        };
    };
    if body == "pass" || body.starts_with("pass ") {
        return format!("does not reproduce on {other}");
    }
    match body
        .strip_prefix("fail ")
        .and_then(|rest| rest.split_once(':').map(|(kind, _)| kind))
    {
        Some(reported_kind) if reported_kind == kind => format!("reproduces on {other}"),
        Some(reported_kind) => format!("reproduces on {other} as {reported_kind}"),
        None => reported.to_owned(),
    }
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
    let failure = execute(&program, &probe, &ExecuteConfig::new())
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
    let minimized = minimize_failure_with(&program, failure.kind, &reproducer(options))
        .unwrap_or_else(|error| fail(&error.to_string()));
    // Never in place: the input is usually a committed fixture, and a shrunk
    // trace is a new artifact rather than a correction of that one.
    let output = minimized_path(path);
    minimized
        .write_ndjson(&output)
        .unwrap_or_else(|error| fail(&format!("{}: {error}", output.display())));
    write_observations(&minimized, &output, options);
    println!(
        "minimized {} from {} to {} action(s), preserving {}; wrote {} and {}",
        path.display(),
        program.actions().len(),
        minimized.actions().len(),
        failure.kind,
        output.display(),
        observations_path(&output).display()
    );
    println!("{}: fail {}", backend(), failure.kind);
    println!("{}", cross_backend_verdict(&output, failure.kind, options));
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two backends talk to each other in this format, so the reader of a
    /// reply has to agree with the writer of one. Both are here.
    #[test]
    fn a_replay_line_reads_back_as_a_verdict() {
        let other = other_backend();
        assert_eq!(
            summarize_replay(&format!("{other}: pass"), "Crash"),
            format!("does not reproduce on {other}")
        );
        assert_eq!(
            summarize_replay(&format!("{other}: fail Crash: overflow at x.rs:1"), "Crash"),
            format!("reproduces on {other}")
        );
        assert_eq!(
            summarize_replay(
                &format!("{other}: fail ProofRejected: veripb said no"),
                "Crash"
            ),
            format!("reproduces on {other} as ProofRejected")
        );
        // Anything not in the format is reported as it arrived rather than
        // guessed at: it is the other process failing to run, not a verdict.
        assert_eq!(
            summarize_replay("error while loading shared libraries", "Crash"),
            "error while loading shared libraries"
        );
        assert_eq!(
            summarize_replay("", "Crash"),
            format!("{other} reported nothing")
        );
    }

    /// A multi-line failure message still ends in a line the isolating parent
    /// reads as a failure, not as unreadable output.
    #[test]
    fn a_multi_line_failure_is_one_verdict_line() {
        let message = "Checking error at <memory>:9\n\nCaused by:\n\tnot implied by RUP";
        let line = format!("dyadic: fail ProofRejected: {}", one_line(message));
        assert_eq!(line.lines().count(), 1);
        assert!(matches!(
            vac_api_fuzz::read_verdict(&line, Some(1), None),
            Isolated::Failed { ref kind, .. } if kind == "ProofRejected"
        ));
    }

    #[test]
    fn observations_sit_beside_their_fixture() {
        assert_eq!(
            observations_path(Path::new("fixtures/crash-seed-1.ndjson")),
            PathBuf::from("fixtures/crash-seed-1.observations.json")
        );
    }
}
