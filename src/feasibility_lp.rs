//! The restricted LP the Farkas oracle builds at a fixpoint
//! (`src/vac/oracle.rs`), in the layout HiGHS takes. It does not depend on
//! HiGHS: the least-squares backend reads it too.

/// An LP `min cost·x`, `row_lower ≤ A x ≤ row_upper`, `col_lower ≤ x ≤
/// col_upper`. `A` is stored by rows (`start` indexes rows) unless `colwise`.
/// A feasibility LP leaves `cost` empty. The caller fills the vectors and
/// reuses them.
#[derive(Default)]
pub struct FeasibilityLp {
    pub colwise: bool,
    pub cost: Vec<f64>,
    pub col_lower: Vec<f64>,
    pub col_upper: Vec<f64>,
    pub row_lower: Vec<f64>,
    pub row_upper: Vec<f64>,
    pub row_start: Vec<i32>,
    pub index: Vec<i32>,
    pub value: Vec<f64>,
    /// Stop the simplex after this many iterations (`Outcome::IterationLimit`).
    pub iteration_limit: Option<u64>,
}

impl FeasibilityLp {
    pub fn clear(&mut self) {
        self.cost.clear();
        self.col_lower.clear();
        self.col_upper.clear();
        self.row_lower.clear();
        self.row_upper.clear();
        self.row_start.clear();
        self.index.clear();
        self.value.clear();
        self.iteration_limit = None;
    }
}
