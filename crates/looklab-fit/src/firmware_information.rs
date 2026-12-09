// SPDX-License-Identifier: AGPL-3.0-or-later
//! Data-only square-root design reduction in caller-supplied coordinate units.
//!
//! Rows are already weighted. No prior, damping or likelihood curvature is added here.

/// An incremental Givens QR factor, with the original observation row count.
pub(crate) struct DataDesign {
    columns: usize,
    rows: usize,
    r: Vec<f64>,
    scratch: Vec<f64>,
}

/// Rank uses the same absolute `tau` for nuisance and residual singular values.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ContrastRank {
    pub rows: usize,
    pub columns: usize,
    pub nuisance_columns: usize,
    pub nuisance_rank: usize,
    pub sigma_max: f64,
    pub tau: f64,
    /// Descending, in the supplied contrast coordinates.
    pub residual_singular_values: [f64; 2],
    /// Unit right singular vector of the weaker residual direction (sign arbitrary).
    pub weak_direction: [f64; 2],
    pub rank: usize,
}

impl DataDesign {
    pub(crate) fn new(columns: usize) -> Self {
        Self {
            columns,
            rows: 0,
            r: vec![0.0; columns * columns],
            scratch: vec![0.0; columns],
        }
    }

    pub(crate) fn append(&mut self, row: &[f64]) -> Result<(), &'static str> {
        if row.len() != self.columns || row.iter().any(|v| !v.is_finite()) {
            return Err("invalid design row");
        }
        self.scratch.copy_from_slice(row);
        self.absorb()?;
        self.rows = self
            .rows
            .checked_add(1)
            .ok_or("design row count overflow")?;
        Ok(())
    }

    fn absorb(&mut self) -> Result<(), &'static str> {
        let p = self.columns;
        for j in 0..p {
            let y = self.scratch[j];
            if y == 0.0 {
                continue;
            }
            let x = self.r[j * p + j];
            let h = libm::hypot(x, y);
            if !h.is_finite() {
                return Err("nonfinite design factor");
            }
            let c = x / h;
            let s = y / h;
            self.r[j * p + j] = h;
            for k in j + 1..p {
                let a = self.r[j * p + k];
                let b = self.scratch[k];
                let top = c * a + s * b;
                let bottom = -s * a + c * b;
                if !top.is_finite() || !bottom.is_finite() {
                    return Err("nonfinite design factor");
                }
                self.r[j * p + k] = top;
                self.scratch[k] = bottom;
            }
        }
        Ok(())
    }

    /// Embed a capture-local factor in global coordinates. The map must be injective;
    /// each entry gives the global slot of the corresponding local coordinate.
    pub(crate) fn merge(&mut self, local: &Self, column_map: &[usize]) -> Result<(), &'static str> {
        if column_map.len() != local.columns
            || column_map
                .iter()
                .enumerate()
                .any(|(i, &j)| j >= self.columns || column_map[..i].contains(&j))
        {
            return Err("invalid design column map");
        }
        let rows = self
            .rows
            .checked_add(local.rows)
            .ok_or("design row count overflow")?;
        for i in 0..local.columns {
            // With absent leading coordinates, even a single row can populate
            // late rows of the triangular factor.
            if local.r[i * local.columns + i..(i + 1) * local.columns]
                .iter()
                .all(|&x| x == 0.0)
            {
                continue;
            }
            self.scratch.fill(0.0);
            for (j, &slot) in column_map.iter().enumerate().skip(i) {
                self.scratch[slot] = local.r[i * local.columns + j];
            }
            self.absorb()?;
        }
        self.rows = rows;
        Ok(())
    }

    /// Restrict to the caller's ordinary orthonormal legal tangent basis. Each vector
    /// is one basis column in the original scaled parameter coordinates.
    pub(crate) fn tangent(&self, basis_columns: &[Vec<f64>]) -> Result<Self, &'static str> {
        if basis_columns.len() > self.columns
            || basis_columns
                .iter()
                .any(|v| v.len() != self.columns || v.iter().any(|x| !x.is_finite()))
        {
            return Err("invalid design tangent basis");
        }
        let mut out = Self::new(basis_columns.len());
        for i in 0..self.columns {
            if self.r[i * self.columns + i..(i + 1) * self.columns]
                .iter()
                .all(|&x| x == 0.0)
            {
                continue;
            }
            for (j, basis) in basis_columns.iter().enumerate() {
                out.scratch[j] = self.r[i * self.columns + i..(i + 1) * self.columns]
                    .iter()
                    .zip(&basis[i..])
                    .map(|(a, b)| a * b)
                    .sum();
                if !out.scratch[j].is_finite() {
                    return Err("nonfinite tangent design");
                }
            }
            out.absorb()?;
        }
        out.rows = self.rows;
        Ok(out)
    }

    /// Compute numerical rank after orthogonally removing all nuisance directions.
    /// The two specified slots must be actual contrast coordinates of the legal basis.
    pub(crate) fn contrast_rank(&self, contrast: [usize; 2]) -> Result<ContrastRank, &'static str> {
        let p = self.columns;
        if contrast[0] >= p || contrast[1] >= p || contrast[0] == contrast[1] {
            return Err("invalid contrast slots");
        }
        // Common normalization avoids overflow/underflow in the orthogonal solves;
        // the absolute tolerance is computed in this same normalization exactly once.
        let scale = self.r.iter().fold(0.0_f64, |a, b| a.max(b.abs()));
        let divisor = if scale == 0.0 { 1.0 } else { scale };
        let column = |j| {
            (0..p)
                .map(|i| self.r[i * p + j] / divisor)
                .collect::<Vec<_>>()
        };
        let mut full: Vec<_> = (0..p).map(column).collect();
        jacobi(&mut full, None)?;
        let sigma_max = full.iter().map(|v| norm(v)).fold(0.0_f64, f64::max);
        let tau = f64::EPSILON * self.rows.max(p) as f64 * sigma_max;
        drop(full);

        let mut nuisance: Vec<_> = (0..p)
            .filter(|j| !contrast.contains(j))
            .map(column)
            .collect();
        jacobi(&mut nuisance, None)?;
        nuisance.retain_mut(|v| {
            let s = norm(v);
            if s > tau {
                for x in v {
                    *x /= s;
                }
                true
            } else {
                false
            }
        });
        let mut residual = [column(contrast[0]), column(contrast[1])];
        // Modified orthogonal projection with a second pass to remove roundoff
        // leakage along the retained nuisance singular vectors.
        for z in &mut residual {
            for _ in 0..2 {
                for u in &nuisance {
                    let a = dot(u, z);
                    for (x, y) in z.iter_mut().zip(u) {
                        *x -= a * y;
                    }
                }
            }
        }
        let mut right = [[1.0, 0.0], [0.0, 1.0]];
        jacobi(&mut residual, Some(&mut right))?;
        let mut s = [norm(&residual[0]), norm(&residual[1])];
        if s[0] < s[1] {
            s.swap(0, 1);
            right.swap(0, 1);
        }
        let rank = s.iter().filter(|&&x| x > tau).count();
        let result = ContrastRank {
            rows: self.rows,
            columns: p,
            nuisance_columns: p - 2,
            nuisance_rank: nuisance.len(),
            sigma_max: sigma_max * divisor,
            tau: tau * divisor,
            residual_singular_values: s.map(|x| x * divisor),
            weak_direction: right[1],
            rank,
        };
        if !result.sigma_max.is_finite()
            || !result.tau.is_finite()
            || result
                .residual_singular_values
                .iter()
                .any(|x| !x.is_finite())
        {
            return Err("nonfinite design singular values");
        }
        Ok(result)
    }
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn norm(v: &[f64]) -> f64 {
    v.iter().fold(0.0, |s, &x| libm::hypot(s, x))
}

/// Cyclic one-sided Jacobi SVD: the output columns are left singular vectors
/// times singular values. Only the two-column residual needs right vectors.
fn jacobi(
    columns: &mut [Vec<f64>],
    mut right: Option<&mut [[f64; 2]; 2]>,
) -> Result<(), &'static str> {
    let scale = columns.iter().map(|v| norm(v)).fold(0.0_f64, f64::max);
    // Columns below this floor cannot exceed the rank cutoff of the full design.
    // Ignore their angles, not their magnitudes; otherwise roundoff-scale null
    // columns can keep a rank-deficient Jacobi solve rotating indefinitely.
    let floor = f64::EPSILON * scale;
    for _ in 0..100 {
        let mut changed = false;
        for i in 0..columns.len() {
            for j in i + 1..columns.len() {
                let (left, tail) = columns.split_at_mut(j);
                let a = &mut left[i];
                let b = &mut tail[0];
                let na = norm(a);
                let nb = norm(b);
                if na <= floor || nb <= floor {
                    continue;
                }
                let corr: f64 = a
                    .iter()
                    .zip(b.iter())
                    .map(|(x, y)| (x / na) * (y / nb))
                    .sum();
                if corr.abs() <= 2.0 * f64::EPSILON {
                    continue;
                }
                let m = na.max(nb);
                let x = na / m;
                let y = nb / m;
                let cross = corr * x * y;
                let delta = (y - x) * (y + x);
                let two = 2.0 * cross;
                let t = if delta == 0.0 {
                    1.0
                } else {
                    two / (delta + libm::copysign(libm::hypot(delta, two), delta))
                };
                let c = 1.0 / libm::hypot(1.0, t);
                let s = c * t;
                for (u, v) in a.iter_mut().zip(b.iter_mut()) {
                    let (x, y) = (*u, *v);
                    *u = c * x - s * y;
                    *v = s * x + c * y;
                }
                if let Some(r) = right.as_deref_mut() {
                    for k in 0..2 {
                        let (x, y) = (r[i][k], r[j][k]);
                        r[i][k] = c * x - s * y;
                        r[j][k] = s * x + c * y;
                    }
                }
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }
    }
    Err("design SVD did not converge")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn design<const P: usize>(rows: &[[f64; P]]) -> DataDesign {
        let mut d = DataDesign::new(P);
        for row in rows {
            d.append(row).unwrap();
        }
        d
    }

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-12 * b.abs().max(1.0), "{a} != {b}");
    }

    #[test]
    fn nuisance_aliases_remove_both_contrasts() {
        let d = design(&[[2., 1., 1., 2.], [1., 2., 2., 1.], [3., 3., 3., 3.]]);
        let r = d.contrast_rank([2, 3]).unwrap();
        assert_eq!(r.nuisance_rank, 2);
        assert_eq!(r.rank, 0);
        assert!(r.residual_singular_values[0] <= r.tau);
    }

    #[test]
    fn single_direction_reports_actual_weak_vector() {
        let d = design(&[[1., 1., 2.], [0., 2., 4.], [0., -1., -2.]]);
        let r = d.contrast_rank([1, 2]).unwrap();
        assert_eq!(r.rank, 1);
        close(r.residual_singular_values[0], 5.0);
        close(r.weak_direction[0] + 2.0 * r.weak_direction[1], 0.0);
        close(norm(&r.weak_direction), 1.0);
    }

    #[test]
    fn independent_contrasts_have_two_directions() {
        let d = design(&[[4., 0., 0.], [0., 2., 0.], [0., 0., 3.]]);
        let r = d.contrast_rank([1, 2]).unwrap();
        assert_eq!(r.rank, 2);
        close(r.sigma_max, 4.0);
        close(r.residual_singular_values[0], 3.0);
        close(r.residual_singular_values[1], 2.0);
        close(r.weak_direction[0].abs(), 1.0);
    }

    #[test]
    fn same_absolute_cutoff_for_nuisance_and_contrast() {
        let e = f64::EPSILON;
        for scale in [1e-100, 1.0, 1e100] {
            let d = design(&[
                [scale, 0., 0., 0.],
                [0., 2. * e * scale, 0., 0.],
                [0., 0., 8. * e * scale, 0.],
                [0., 0., 0., 2. * e * scale],
            ]);
            let r = d.contrast_rank([2, 3]).unwrap();
            assert_eq!(r.nuisance_rank, 1);
            assert_eq!(r.rank, 1);
            close(r.tau / (e * scale), 4.0);
            close(r.residual_singular_values[1] / (e * scale), 2.0);
        }
    }

    #[test]
    fn single_sparse_row_survives_merge_and_tangent() {
        let local = design(&[[0., 0., 3.]]);
        let mut global = DataDesign::new(3);
        global.merge(&local, &[0, 1, 2]).unwrap();
        let basis = [vec![0., 0., 1.], vec![0., 1., 0.]];
        for r in [
            global.contrast_rank([2, 1]).unwrap(),
            global
                .tangent(&basis)
                .unwrap()
                .contrast_rank([0, 1])
                .unwrap(),
        ] {
            assert_eq!(r.rows, 1);
            assert_eq!(r.rank, 1);
            close(r.residual_singular_values[0], 3.0);
        }
    }

    #[test]
    fn sparse_merge_and_tangent_preserve_original_rows() {
        let first = design(&[[1., 2.], [2., 1.], [1., 2.]]);
        let second = design(&[[3., 4.], [0., 5.]]);
        let mut merged = DataDesign::new(3);
        merged.merge(&first, &[2, 0]).unwrap();
        merged.merge(&second, &[1, 0]).unwrap();
        let dense = design(&[
            [2., 0., 1.],
            [1., 0., 2.],
            [2., 0., 1.],
            [4., 3., 0.],
            [5., 0., 0.],
        ]);
        let a = merged.contrast_rank([1, 2]).unwrap();
        let b = dense.contrast_rank([1, 2]).unwrap();
        assert_eq!(a.rows, 5);
        assert_eq!(a.rank, b.rank);
        close(a.sigma_max, b.sigma_max);
        for i in 0..2 {
            close(a.residual_singular_values[i], b.residual_singular_values[i]);
        }
        let basis = [vec![0., 1., 0.], vec![0., 0., 1.]];
        let t = merged
            .tangent(&basis)
            .unwrap()
            .contrast_rank([0, 1])
            .unwrap();
        assert_eq!(t.rows, 5);
        assert_eq!(t.rank, 2);
        close(t.residual_singular_values[0], 3.0);
        close(t.residual_singular_values[1], libm::sqrt(6.0));
    }

    #[test]
    fn duplicate_rows_increase_information_not_rank() {
        let d = design(&[[1., 2.], [1., 2.]]);
        let s = design(&[[1., 2.]]);
        let a = d.contrast_rank([0, 1]).unwrap();
        let b = s.contrast_rank([0, 1]).unwrap();
        assert_eq!(a.rank, 1);
        assert_eq!(a.rank, b.rank);
        close(
            a.residual_singular_values[0],
            libm::sqrt(2.0) * b.residual_singular_values[0],
        );
    }
}
