use std::path::PathBuf;

use vac_api_fuzz::{GenerateConfig, generate};

fn main() {
    let mut args = std::env::args_os().skip(1);
    let seed = args
        .next()
        .and_then(|value| value.to_str()?.parse().ok())
        .unwrap_or(0);
    let output = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("vac-api-fuzz-{seed}.ndjson")));
    if args.next().is_some() {
        eprintln!("usage: vac-api-fuzz [SEED] [OUTPUT.ndjson]");
        std::process::exit(2);
    }

    let program = generate(seed, GenerateConfig::default());
    if let Err(error) = program.write_ndjson(&output) {
        eprintln!("{}: {error}", output.display());
        std::process::exit(1);
    }
    println!("{}", output.display());
}
