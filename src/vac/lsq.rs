//! The oracle's least-squares backend (*Experimental*, `--oracle-backend
//! least-squares`): a Farkas certificate of the restricted LP without an LP
//! solver.
//!
//! The restricted LP (`oracle.rs`) asks for `x ∈ [0,1]^F` with
//! `lower_r ≤ a_r·x ≤ upper_r` per row. With a slack `s_r ∈ [0, upper_r −
//! lower_r]` (unbounded where the row has no upper side, 0 on an equality),
//! that is `lower + s − A x = 0`. The backend minimises
//!
//!   ‖W (lower + s − A x)‖²   over the box,
//!
//! W the diagonal of row weights (`1/‖a_r‖`, or 1). If the minimum is not
//! zero, the residual `R` at the minimiser separates `W·lower` from the image
//! of the box (projection theorem), so `W R` is a certificate: a nonnegative
//! weight on every row without an upper side, the sign convention of the
//! simplex ray. The solve is approximate: projected coordinate descent,
//! Gauss–Seidel over the free columns, then the exact slack updates, for a
//! fixed number of passes, warm-started from the previous call. Its residual
//! is handed on as the ray, and the oracle's exact rebuild and margin check
//! decide whether it is a direction. An inaccurate solve costs ticks, never
//! soundness.
//!
//! The method: `docs/ALGORITHM.md` §6.6; its measurements: `docs/NOTEBOOK.md`
//! ("The Farkas oracle by least squares" and the entries after it) and the
//! `lsq-ascent` baseline.

use crate::feasibility_lp::FeasibilityLp;
use crate::model::{ConstraintId, VarId};
pub use crate::oracle_log::LsqSample;

/// The backend's state: the warm start, by model column and row, and buffers
/// reused from call to call.
#[derive(Default)]
pub struct LeastSquares {
    /// Each model column's last value, ½ before its first call.
    x_var: Vec<f64>,
    /// Each model row's last slack, unscaled, 0 before its first call.
    s_row: Vec<f64>,
    x: Vec<f64>,
    s: Vec<f64>,
    /// The slack's upper bound, scaled.
    u: Vec<f64>,
    w: Vec<f64>,
    /// The scaled right-hand side (`lower`).
    b: Vec<f64>,
    res: Vec<f64>,
    /// The restricted matrix by columns, scaled.
    col_start: Vec<usize>,
    col_row: Vec<u32>,
    col_val: Vec<f64>,
    cn2: Vec<f64>,
    fill: Vec<usize>,
}

/// How [`LeastSquares::run_planned`] runs one batch of passes.
pub struct RunPlan {
    pub passes: u64,
    /// Sample for the oracle log every this many passes (0: never).
    pub log_every: u64,
    /// Stop the batch at this pass when q falls below this threshold.
    pub stop: Option<(u64, f64)>,
    /// Sample q at the middle and the end of the batch.
    pub trend: bool,
}

/// What [`LeastSquares::run_planned`] did.
pub struct RunOutcome {
    pub done: u64,
    /// Stopped by `RunPlan::stop`.
    pub stopped: bool,
    /// q at the middle and the end (NaN unless `RunPlan::trend`).
    pub q_mid: f64,
    pub q_end: f64,
    /// Samples taken for the options (not for the log alone).
    pub samples: u64,
}

/// What one call reads: the restricted LP and how its columns and rows map
/// to the model's.
pub struct LsqInput<'a> {
    pub lp: &'a FeasibilityLp,
    /// Model column of each free column.
    pub free_vars: &'a [VarId],
    /// Model row of each LP row.
    pub rows: &'a [ConstraintId],
    pub num_vars: usize,
    pub num_rows: usize,
    pub row_scale: bool,
    pub warm: bool,
}

impl LeastSquares {
    /// Run at most `passes` passes on `input`'s restricted LP and write the
    /// residual, as weights per LP row, into `ray`: [`Self::prepare`],
    /// [`Self::run`] and [`Self::finish`] in turn. Returns whether the
    /// residual is zero.
    #[cfg(test)]
    pub fn solve(&mut self, input: &LsqInput<'_>, passes: u64, ray: &mut Vec<f64>) -> bool {
        self.prepare(input);
        self.run(input.lp, passes);
        self.finish(input, ray)
    }

    /// Set up a call on `input`'s restricted LP: the row weights, scaled
    /// right-hand sides and slack bounds, the matrix by columns, and the
    /// starting point and its residual. O(entries + rows + free columns).
    pub fn prepare(&mut self, input: &LsqInput<'_>) {
        let lp = input.lp;
        let (nf, nr) = (lp.col_lower.len(), lp.row_lower.len());
        let entries = lp.index.len();
        if self.x_var.len() < input.num_vars {
            self.x_var.resize(input.num_vars, 0.5);
        }
        if self.s_row.len() < input.num_rows {
            self.s_row.resize(input.num_rows, 0.0);
        }
        let row_end = |r: usize| lp.row_start.get(r + 1).map_or(entries, |&e| e as usize);

        // Row weights, scaled right-hand sides and slack bounds.
        self.w.clear();
        self.b.clear();
        self.u.clear();
        self.s.clear();
        for r in 0..nr {
            let span = lp.row_start[r] as usize..row_end(r);
            let n2: f64 = lp.value[span].iter().map(|a| a * a).sum();
            let w = if input.row_scale && n2 > 0.0 {
                1.0 / n2.sqrt()
            } else {
                1.0
            };
            let (lo, up) = (lp.row_lower[r], lp.row_upper[r]);
            let u = if up.is_infinite() {
                f64::INFINITY
            } else {
                (up - lo).max(0.0) * w
            };
            self.w.push(w);
            self.b.push(lo * w);
            self.u.push(u);
            let s = if input.warm {
                self.s_row[input.rows[r].0 as usize] * w
            } else {
                0.0
            };
            self.s.push(s.clamp(0.0, u));
        }

        // The matrix by columns.
        self.col_start.clear();
        self.col_start.resize(nf + 1, 0);
        for &k in &lp.index {
            self.col_start[k as usize + 1] += 1;
        }
        for k in 0..nf {
            self.col_start[k + 1] += self.col_start[k];
        }
        self.fill.clear();
        self.fill.extend_from_slice(&self.col_start[..nf]);
        self.col_row.clear();
        self.col_row.resize(entries, 0);
        self.col_val.clear();
        self.col_val.resize(entries, 0.0);
        for r in 0..nr {
            for e in lp.row_start[r] as usize..row_end(r) {
                let k = lp.index[e] as usize;
                let at = self.fill[k];
                self.col_row[at] = r as u32;
                self.col_val[at] = lp.value[e] * self.w[r];
                self.fill[k] += 1;
            }
        }
        self.cn2.clear();
        self.cn2.extend((0..nf).map(|k| {
            self.col_val[self.col_start[k]..self.col_start[k + 1]]
                .iter()
                .map(|a| a * a)
                .sum::<f64>()
        }));

        // The start, and its residual.
        self.x.clear();
        self.x.extend(input.free_vars.iter().map(|v| {
            if input.warm {
                self.x_var[v.0 as usize]
            } else {
                0.5
            }
        }));
        self.res.clear();
        self.res
            .extend(self.b.iter().zip(&self.s).map(|(b, s)| b + s));
        for k in 0..nf {
            let xk = self.x[k];
            for e in self.col_start[k]..self.col_start[k + 1] {
                self.res[self.col_row[e] as usize] -= self.col_val[e] * xk;
            }
        }
    }

    /// The objective at the current point, `‖W (lower + s − A x)‖²`.
    /// O(rows); read by the oracle log only.
    pub fn objective(&self) -> f64 {
        self.res.iter().map(|r| r * r).sum()
    }

    /// Run at most `passes` passes from the prepared point, stopping early
    /// once the residual vanishes. Returns the passes run.
    pub fn run(&mut self, lp: &FeasibilityLp, passes: u64) -> u64 {
        let tiny = |res: &[f64], b: &[f64], w: &[f64]| {
            res.iter()
                .zip(b.iter().zip(w))
                .all(|(r, (b, w))| r.abs() <= 1e-12 * (w + b.abs()))
        };
        let mut done = 0;
        while done < passes {
            if tiny(&self.res, &self.b, &self.w) {
                break;
            }
            self.pass(lp);
            done += 1;
        }
        done
    }

    /// [`Self::run`] with checkpoints: the point is sampled
    /// ([`Self::sample`]) every `plan.log_every` passes for `log` (with the
    /// pass numbers offset by `offset`, and once before the first pass), at
    /// `plan.stop`'s pass, where the call stops if the sample's
    /// [`LsqSample::q`] is below the threshold, and at the middle and the end
    /// when `plan.trend` asks for them. Sampling reads the state only, so up
    /// to a stop the iterates are those of `run`. `samples` in the result
    /// counts the samples the options needed (the caller charges those; the
    /// log's alone are free).
    pub fn run_planned(
        &mut self,
        lp: &FeasibilityLp,
        plan: &RunPlan,
        offset: u32,
        mut log: Option<&mut Vec<LsqSample>>,
    ) -> RunOutcome {
        let passes = plan.passes;
        let mid = passes / 2;
        let mut out = RunOutcome {
            done: 0,
            stopped: false,
            q_mid: f64::NAN,
            q_end: f64::NAN,
            samples: 0,
        };
        if let Some(l) = log.as_deref_mut() {
            l.push(self.sample(lp, offset));
        }
        while out.done < passes {
            let done = out.done;
            let mut next = passes;
            if log.is_some() && plan.log_every > 0 {
                next = next.min((done / plan.log_every + 1) * plan.log_every);
            }
            if let Some((p, _)) = plan.stop
                && p > done
            {
                next = next.min(p);
            }
            if plan.trend && mid > done {
                next = next.min(mid);
            }
            let want = next - done;
            let n = self.run(lp, want);
            out.done += n;
            let short = n < want;
            if n == 0 {
                break;
            }
            let d = out.done;
            let at_stop = plan.stop.is_some_and(|(p, _)| p == d) && !short;
            let at_mid = plan.trend && d == mid && !short;
            let at_end = plan.trend && (d == passes || short);
            let logged = log.is_some()
                && plan.log_every > 0
                && (d.is_multiple_of(plan.log_every) || d == passes || short);
            if at_stop || at_mid || at_end || logged {
                let smp = self.sample(lp, offset.saturating_add(d as u32));
                if at_stop || at_mid || at_end {
                    out.samples += 1;
                }
                if let Some(l) = log.as_deref_mut()
                    && logged
                {
                    l.push(smp);
                }
                if at_mid {
                    out.q_mid = smp.q();
                }
                if at_end {
                    out.q_end = smp.q();
                }
                if at_stop && plan.stop.is_some_and(|(_, tau)| smp.q() < tau) {
                    out.stopped = true;
                    break;
                }
            }
            if short {
                break;
            }
        }
        out
    }

    /// The current point's distance bounds: the objective `‖R‖²` (an upper
    /// bound on the squared distance from `lower` to the image of the box,
    /// `{A x − s}`), and the margin of `y`, the residual projected as in
    /// [`Self::finish`]: `y·lower − max over the box of y·(A x − s)`. A
    /// positive margin makes `y` a certificate, and `margin / ‖y‖` a lower
    /// bound on that distance. All in the scaled rows. O(entries + rows).
    pub fn sample(&self, lp: &FeasibilityLp, pass: u32) -> LsqSample {
        let nr = lp.row_lower.len();
        let y = |r: usize| {
            let v = self.res[r];
            let keep = v.abs() > 1e-12 * (self.w[r] + self.b[r].abs())
                && !(v < 0.0 && self.u[r].is_infinite());
            if keep { v } else { 0.0 }
        };
        let (mut margin, mut ray_norm2) = (0.0, 0.0);
        for r in 0..nr {
            let v = y(r);
            ray_norm2 += v * v;
            margin += v * self.b[r];
            if v < 0.0 {
                margin += v * self.u[r];
            }
        }
        for k in 0..self.x.len() {
            let g: f64 = (self.col_start[k]..self.col_start[k + 1])
                .map(|e| self.col_val[e] * y(self.col_row[e] as usize))
                .sum();
            margin -= g.max(0.0);
        }
        LsqSample {
            pass,
            objective: self.objective(),
            margin,
            ray_norm: ray_norm2.sqrt(),
        }
    }

    /// Save the warm start and write the residual, projected onto the cone
    /// of certificates, into `ray`. Returns whether it is zero (the
    /// restricted LP nearly feasible). O(free columns + rows).
    pub fn finish(&mut self, input: &LsqInput<'_>, ray: &mut Vec<f64>) -> bool {
        let nr = input.lp.row_lower.len();
        // Save the warm start.
        for (k, v) in input.free_vars.iter().enumerate() {
            self.x_var[v.0 as usize] = self.x[k];
        }
        for (r, c) in input.rows.iter().enumerate() {
            self.s_row[c.0 as usize] = self.s[r] / self.w[r];
        }

        // The residual projected onto the cone of certificates: a row without
        // an upper side takes no negative weight (its slack would absorb it),
        // and entries below a relative 1e-12 are rounding.
        ray.clear();
        let mut any = false;
        for r in 0..nr {
            let v = self.res[r];
            let keep = v.abs() > 1e-12 * (self.w[r] + self.b[r].abs())
                && !(v < 0.0 && self.u[r].is_infinite());
            ray.push(if keep { self.w[r] * v } else { 0.0 });
            any |= keep;
        }
        !any
    }

    /// One pass: each free column's exact minimiser along its coordinate,
    /// clamped to [0,1]; then each slack's.
    fn pass(&mut self, lp: &FeasibilityLp) {
        let nf = self.x.len();
        for k in 0..nf {
            if self.cn2[k] == 0.0 {
                continue;
            }
            let span = self.col_start[k]..self.col_start[k + 1];
            let mut g = 0.0;
            for e in span.clone() {
                g += self.col_val[e] * self.res[self.col_row[e] as usize];
            }
            let xn = (self.x[k] + g / self.cn2[k]).clamp(0.0, 1.0);
            let dx = xn - self.x[k];
            if dx != 0.0 {
                self.x[k] = xn;
                for e in span {
                    self.res[self.col_row[e] as usize] -= self.col_val[e] * dx;
                }
            }
        }
        for r in 0..lp.row_lower.len() {
            let u = self.u[r];
            if u == 0.0 {
                continue;
            }
            let sn = (self.s[r] - self.res[r]).clamp(0.0, u);
            self.res[r] += sn - self.s[r];
            self.s[r] = sn;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A row of a test LP: its terms (free column, coefficient), lower and
    /// upper side.
    type Row<'a> = (&'a [(i32, f64)], f64, f64);

    fn lp(rows: &[Row<'_>], free: usize) -> FeasibilityLp {
        let mut lp = FeasibilityLp::default();
        lp.col_lower.resize(free, 0.0);
        lp.col_upper.resize(free, 1.0);
        for (terms, lo, up) in rows {
            lp.row_start.push(lp.index.len() as i32);
            for &(k, a) in *terms {
                lp.index.push(k);
                lp.value.push(a);
            }
            lp.row_lower.push(*lo);
            lp.row_upper.push(*up);
        }
        lp
    }

    fn run(lp: &FeasibilityLp, passes: u64, row_scale: bool) -> (bool, Vec<f64>) {
        let free: Vec<VarId> = (0..lp.col_lower.len() as u32).map(VarId).collect();
        let rows: Vec<ConstraintId> = (0..lp.row_lower.len() as u32).map(ConstraintId).collect();
        let mut ls = LeastSquares::default();
        let mut ray = vec![];
        let out = ls.solve(
            &LsqInput {
                lp,
                free_vars: &free,
                rows: &rows,
                num_vars: free.len(),
                num_rows: rows.len(),
                row_scale,
                warm: true,
            },
            passes,
            &mut ray,
        );
        (out, ray)
    }

    /// The best the box can do against `ray`, less its right-hand side: the
    /// margin is positive when the ray certifies infeasibility.
    fn margin(lp: &FeasibilityLp, ray: &[f64]) -> f64 {
        let mut best = vec![0.0; lp.col_lower.len()];
        let mut rhs = 0.0;
        for (r, &y) in ray.iter().enumerate() {
            let end = lp
                .row_start
                .get(r + 1)
                .map_or(lp.index.len(), |&e| e as usize);
            for e in lp.row_start[r] as usize..end {
                best[lp.index[e] as usize] += y * lp.value[e];
            }
            if y > 0.0 {
                rhs += y * lp.row_lower[r];
            } else if y < 0.0 {
                rhs += y * lp.row_upper[r];
            }
        }
        rhs - best.iter().map(|c: &f64| c.max(0.0)).sum::<f64>()
    }

    #[test]
    fn a_feasible_system_has_a_vanishing_residual() {
        // x0 + x1 ≥ 1, x0 − x1 = 0: x = (½, ½).
        let lp = lp(
            &[
                (&[(0, 1.0), (1, 1.0)], 1.0, f64::INFINITY),
                (&[(0, 1.0), (1, -1.0)], 0.0, 0.0),
            ],
            2,
        );
        for scale in [false, true] {
            let (out, ray) = run(&lp, 200, scale);
            assert!(out, "residual {ray:?}");
        }
    }

    #[test]
    fn an_infeasible_system_gives_a_certificate() {
        // x0 + x1 ≥ 3 over [0,1]²: no point; x0 + x1 + x2 ≥ 2, x0 + x1 ≤ 0.
        let a = lp(&[(&[(0, 1.0), (1, 1.0)], 3.0, f64::INFINITY)], 2);
        let b = lp(
            &[
                (&[(0, 1.0), (1, 1.0), (2, 1.0)], 2.0, f64::INFINITY),
                (&[(0, 1.0), (1, 1.0)], 0.0, 0.0),
            ],
            3,
        );
        for lp in [a, b] {
            for scale in [false, true] {
                let (out, ray) = run(&lp, 200, scale);
                assert!(!out);
                assert!(margin(&lp, &ray) > 0.0, "ray {ray:?}");
            }
        }
    }

    #[test]
    fn warm_start_carries_over() {
        let lp = lp(&[(&[(0, 1.0), (1, 1.0)], 3.0, f64::INFINITY)], 2);
        let free = [VarId(0), VarId(1)];
        let rows = [ConstraintId(0)];
        let input = LsqInput {
            lp: &lp,
            free_vars: &free,
            rows: &rows,
            num_vars: 2,
            num_rows: 1,
            row_scale: true,
            warm: true,
        };
        let mut ls = LeastSquares::default();
        let mut ray = vec![];
        ls.solve(&input, 5, &mut ray);
        assert_eq!(ls.x_var, vec![1.0, 1.0]);
        let out = ls.solve(&input, 5, &mut ray);
        assert!(!out);
    }
}
