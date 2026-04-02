//! Standalone VAC-LP solver binary (§9).
//!
//! Usage: vac-lp [OPTIONS] <input.lp>
//!
//! Options:
//!   --tick-budget <N>      Tick budget (0 = unlimited, default: 0)
//!   --upper-bound <N>      Upper bound for reduced-cost fixing (integer)
//!   --verify-dual          Verify dual multipliers after each iteration (default)
//!   --no-verify-dual       Disable per-iteration dual verification
//!   --output-format <fmt>  text (default) or json
//!   --trace <path>         Write Perfetto trace to <path>
//!   -q, --quiet            Only output the bound value
//!   --verb                 Print progress: one line per VAC theta-level pass

use std::env;
use std::fs;
use std::process;

use vac_lp::debug::set_debug_output_enabled;
use vac_lp::lp_parser::parse_lp;
use vac_lp::rational::Rational;
use vac_lp::solver::{IterPhase, SolveResult, Solver};

fn format_rational_decimal(r: &Rational) -> String {
    const SCALE: i128 = 1_000_000;

    let num = *r.numer() as i128;
    let den = *r.denom() as i128;
    let neg = num < 0;
    let abs_num = num.abs();

    let mut int_part = abs_num / den;
    let scaled_frac = (abs_num % den) * SCALE;
    let mut frac = scaled_frac / den;
    let frac_rem = scaled_frac % den;

    // Round to nearest at the printed precision.
    if frac_rem * 2 >= den {
        frac += 1;
        if frac == SCALE {
            int_part += 1;
            frac = 0;
        }
    }

    format!("{}{}.{:06}", if neg { "-" } else { "" }, int_part, frac)
}

fn main() {
    let args: Vec<String> = env::args().collect();

    let mut input_file: Option<String> = None;
    let mut tick_budget: u64 = u64::MAX;
    let mut upper_bound: Option<Rational> = None;
    let mut output_format = OutputFormat::Text;
    let mut quiet = false;
    let mut verbose = false;
    let mut trace_path: Option<String> = None;
    let mut verify_dual_each_iteration = true;
    let mut debug_output_enabled = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--tick-budget" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --tick-budget requires a value");
                    process::exit(1);
                }
                match args[i].parse::<u64>() {
                    Ok(0) => tick_budget = u64::MAX,
                    Ok(n) => tick_budget = n,
                    Err(_) => {
                        eprintln!("error: invalid tick budget: {}", args[i]);
                        process::exit(1);
                    }
                }
            }
            "--upper-bound" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --upper-bound requires a value");
                    process::exit(1);
                }
                match args[i].parse::<i64>() {
                    Ok(n) => upper_bound = Some(Rational::from(n)),
                    Err(_) => {
                        eprintln!("error: invalid upper bound: {}", args[i]);
                        process::exit(1);
                    }
                }
            }
            "--output-format" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --output-format requires a value");
                    process::exit(1);
                }
                output_format = match args[i].as_str() {
                    "text" => OutputFormat::Text,
                    "json" => OutputFormat::Json,
                    fmt => {
                        eprintln!("error: unknown output format: {}", fmt);
                        process::exit(1);
                    }
                };
            }
            "--verify-dual" => {
                verify_dual_each_iteration = true;
            }
            "--no-verify-dual" => {
                verify_dual_each_iteration = false;
            }
            "-q" | "--quiet" => {
                quiet = true;
            }
            "--verb" => {
                verbose = true;
            }
            "--debug" => {
                debug_output_enabled = true;
            }
            "--no-debug" => {
                debug_output_enabled = false;
            }
            "--trace" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --trace requires a path");
                    process::exit(1);
                }
                trace_path = Some(args[i].clone());
            }
            arg if arg.starts_with('-') => {
                eprintln!("error: unknown option: {}", arg);
                process::exit(1);
            }
            path => {
                if input_file.is_some() {
                    eprintln!("error: multiple input files specified");
                    process::exit(1);
                }
                input_file = Some(path.to_string());
            }
        }
        i += 1;
    }

    let input_path = match input_file {
        Some(p) => p,
        None => {
            eprintln!("Usage: vac-lp [OPTIONS] <input.lp>");
            eprintln!("Options:");
            eprintln!("  --tick-budget <N>     Tick budget (0 = unlimited)");
            eprintln!("  --upper-bound <N>     Upper bound for reduced-cost fixing");
            eprintln!("  --verify-dual         Verify dual multipliers after each iteration");
            eprintln!("  --no-verify-dual      Disable per-iteration dual verification");
            eprintln!("  --output-format <fmt> text (default) or json");
            eprintln!("  -q, --quiet           Only output the bound value");
            eprintln!("  --verb                Print one line per VAC/F0IC iteration");
            eprintln!("  --debug               Enable solver debug output");
            eprintln!("  --no-debug            Disable solver debug output (default)");
            process::exit(1);
        }
    };

    // Read and parse input file.
    if verbose {
        eprintln!("reading {input_path} ...");
    }
    let content = match fs::read_to_string(&input_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: cannot read {}: {}", input_path, e);
            process::exit(1);
        }
    };

    let (model, lp_warning) = match parse_lp(&content) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("parse error: {}", e);
            process::exit(1);
        }
    };

    if !lp_warning.is_empty() && !quiet {
        eprintln!("warning: {}", lp_warning);
    }

    let num_constraints = model.num_constraints;
    let num_vars = model.num_vars;

    // Build solver from model.
    let mut solver = Solver::from_model_with_budget(model, tick_budget);
    solver.set_verify_dual_each_iteration(verify_dual_each_iteration);
    if let Some(ub) = upper_bound {
        solver.set_upper_bound(ub);
    }

    if let Some(ref p) = trace_path {
        vac_lp::trace::set_trace_output(std::path::PathBuf::from(p));
    }

    set_debug_output_enabled(debug_output_enabled);

    let mut iter_num = 0u64;
    let result = if verbose {
        solver.solve_verbose(|info| {
            iter_num += 1;
            let phase = match info.phase {
                IterPhase::Foic => "f0ic",
                IterPhase::VacStep => "step",
                IterPhase::Vac => "vac ",
            };
            let bound_dec = format_rational_decimal(&info.bound);
            let theta_dec = format_rational_decimal(&info.theta);
            eprintln!(
                "{phase} {:4}  bound={:<12} ({})  theta={:<12} ({})  \
                 Δbound={:<12}  ticks={:>10}  Δticks={:>10}  fixed={:>6}",
                iter_num,
                info.bound,
                bound_dec,
                info.theta,
                theta_dec,
                info.bound_delta,
                info.ticks,
                info.ticks_delta,
                info.num_fixed_literals,
            );
        })
    } else {
        solver.solve()
    };

    if let Some(ref p) = trace_path {
        let n = vac_lp::trace::finish_trace();
        if !quiet {
            eprintln!("trace: {} events written to {}", n, p);
        }
    }

    let stop_str = match &result {
        SolveResult::VACConsistent => "VAC-consistent",
        SolveResult::Infeasible => "infeasible",
        SolveResult::BudgetExhausted => "budget-exhausted",
    };

    let bound = solver.lower_bound();
    let ticks = solver.ticks_elapsed();
    let split_pivot_metrics = solver.split_pivot_cache_metrics();

    match output_format {
        OutputFormat::Text => {
            if quiet {
                println!("{}", bound);
            } else {
                println!("Lower bound: {}", bound);
                println!("Ticks: {}", ticks);
                println!("Stop reason: {}", stop_str);
                if split_pivot_metrics.attempts > 0 {
                    let hit_rate = 100.0 * split_pivot_metrics.hits as f64
                        / split_pivot_metrics.attempts as f64;
                    println!(
                        "Cached split pivots: attempts={} hits={} fallbacks={} hit_rate={:.1}%",
                        split_pivot_metrics.attempts,
                        split_pivot_metrics.hits,
                        split_pivot_metrics.fallbacks,
                        hit_rate,
                    );
                } else {
                    println!("Cached split pivots: attempts=0 hits=0 fallbacks=0 hit_rate=0.0%");
                }

                println!();
                println!("Dual solution:");
                for i in 0..num_constraints {
                    let c_id = vac_lp::model::ConstraintId(i as u32);
                    println!("  constraint {}: {}", i, solver.dual_multiplier(c_id));
                }

                println!();
                println!("Reduced costs:");
                for j in 0..num_vars {
                    let v = vac_lp::model::VarId(j as u32);
                    println!(
                        "  x{}: rc[0]={} rc[1]={}",
                        j,
                        solver.reduced_cost(v, false),
                        solver.reduced_cost(v, true)
                    );
                }

                let fixed = solver.fixed_literals();
                if !fixed.is_empty() {
                    println!();
                    println!("Fixed literals ({}):", fixed.len());
                    for &(v, val) in fixed {
                        println!("  x{} = {}", v.0, val as u8);
                    }
                }
            }
        }
        OutputFormat::Json => {
            let dual: Vec<String> = (0..num_constraints)
                .map(|i| {
                    let c_id = vac_lp::model::ConstraintId(i as u32);
                    let m = solver.dual_multiplier(c_id);
                    format!("{{\"num\":{},\"den\":{}}}", m.numer(), m.denom())
                })
                .collect();
            let rc_list: Vec<String> = (0..num_vars)
                .map(|j| {
                    let v = vac_lp::model::VarId(j as u32);
                    let rc0 = solver.reduced_cost(v, false);
                    let rc1 = solver.reduced_cost(v, true);
                    format!(
                        "{{\"rc0\":{{\"num\":{},\"den\":{}}},\"rc1\":{{\"num\":{},\"den\":{}}}}}",
                        rc0.numer(),
                        rc0.denom(),
                        rc1.numer(),
                        rc1.denom()
                    )
                })
                .collect();
            let fixed_list: Vec<String> = solver
                .fixed_literals()
                .iter()
                .map(|&(v, val)| format!("{{\"var\":{},\"val\":{}}}", v.0, val as u8))
                .collect();
            println!(
                "{{\"lower_bound\":{{\"num\":{},\"den\":{}}},\"ticks\":{},\"stop_reason\":\"{}\",\"split_pivot_cache\":{{\"attempts\":{},\"hits\":{},\"fallbacks\":{}}},\"dual\":[{}],\"reduced_costs\":[{}],\"fixed_literals\":[{}]}}",
                bound.numer(),
                bound.denom(),
                ticks,
                stop_str,
                split_pivot_metrics.attempts,
                split_pivot_metrics.hits,
                split_pivot_metrics.fallbacks,
                dual.join(","),
                rc_list.join(","),
                fixed_list.join(",")
            );
        }
    }
}

#[derive(Clone, Copy)]
enum OutputFormat {
    Text,
    Json,
}
