use std::ffi::OsString;
use std::path::PathBuf;

use vac_api_fuzz::{GenerateConfig, execute, generate};

struct Options {
    seed: u64,
    runs: u64,
    generate: GenerateConfig,
    artifacts: PathBuf,
    failures: PathBuf,
    veripb: PathBuf,
    keep_successes: bool,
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

    let mut checkpoints = 0usize;
    let mut failures = 0u64;
    for offset in 0..options.runs {
        let seed = options.seed.wrapping_add(offset);
        let program = generate(seed, options.generate);
        let artifact = options.artifacts.join(format!("seed-{seed}.ndjson"));
        match execute(&program, &artifact, &options.veripb) {
            Ok(report) => {
                checkpoints += report.checkpoints.len();
                if !options.keep_successes {
                    std::fs::remove_file(&artifact).unwrap_or_else(|error| {
                        fail(&format!("{}: {error}", artifact.display()));
                    });
                }
            }
            Err(error) => {
                let kind = error.kind.to_ascii_lowercase().replace('_', "-");
                let fixture = options.failures.join(format!("{kind}-seed-{seed}.ndjson"));
                std::fs::copy(&artifact, &fixture).unwrap_or_else(|copy_error| {
                    fail(&format!(
                        "failed to preserve {} as {}: {copy_error}",
                        artifact.display(),
                        fixture.display()
                    ));
                });
                eprintln!("{error}");
                eprintln!("preserved {}", fixture.display());
                failures += 1;
            }
        }
    }
    println!(
        "completed {} run(s), verified {} solve checkpoint(s), found {} failure(s)",
        options.runs, checkpoints, failures
    );
    if failures != 0 {
        std::process::exit(1);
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
         \x20                    [--failures DIR] [--keep-successes]"
    );
}

fn fail(message: &str) -> ! {
    eprintln!("{message}");
    std::process::exit(1);
}
