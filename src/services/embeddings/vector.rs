//! The arithmetic embeddings need: dot products and weighted means.

/// The dot product of two vectors of the same length; `None` when the lengths differ.
#[must_use]
pub fn dot(a: &[f32], b: &[f32]) -> Option<f32> {
    (a.len() == b.len()).then(|| a.iter().zip(b).map(|(x, y)| x * y).sum())
}

/// The weighted mean of `vectors`, scaled to unit length.
///
/// `None` when there are none, when their lengths differ, or when the sum is
/// all zero and so has no direction.
#[must_use]
pub fn weighted_mean(vectors: &[(&[f32], f32)]) -> Option<Vec<f32>> {
    let (first, _) = vectors.first()?;
    if vectors
        .iter()
        .any(|(vector, _)| vector.len() != first.len())
    {
        return None;
    }
    let mut sum = vec![0.0_f32; first.len()];
    for &(vector, weight) in vectors {
        for (total, value) in sum.iter_mut().zip(vector) {
            *total = value.mul_add(weight, *total);
        }
    }
    // Scaling to unit length also does the mean's division by the total weight.
    let norm = dot(&sum, &sum)?.sqrt();
    (norm > 0.0).then(|| sum.into_iter().map(|total| total / norm).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `a` and `b` are equal within the rounding of `f32` arithmetic.
    const fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1.0e-5
    }

    #[test]
    fn dot_of_orthogonal_and_identical_unit_vectors() {
        let orthogonal = dot(&[1.0, 0.0], &[0.0, 1.0]).expect("one length");
        let identical = dot(&[0.6, 0.8], &[0.6, 0.8]).expect("one length");

        assert!(close(orthogonal, 0.0), "{orthogonal}");
        assert!(close(identical, 1.0), "{identical}");
    }

    #[test]
    fn dot_of_mismatched_lengths_is_none() {
        assert_eq!(dot(&[1.0], &[1.0, 0.0]), None, "no product");
    }

    #[test]
    fn a_mean_without_a_direction_is_none() {
        let opposite: [(&[f32], f32); 2] = [(&[1.0, 0.0], 1.0), (&[-1.0, 0.0], 1.0)];
        let mixed: [(&[f32], f32); 2] = [(&[1.0, 0.0], 1.0), (&[1.0], 1.0)];

        assert_eq!(weighted_mean(&opposite), None, "the sum is zero");
        assert_eq!(weighted_mean(&mixed), None, "mixed lengths");
        assert_eq!(weighted_mean(&[]), None, "nothing to average");
    }

    #[test]
    fn weights_shift_the_unit_mean() {
        let vectors: [(&[f32], f32); 2] = [(&[1.0, 0.0], 1.0), (&[0.0, 1.0], 3.0)];

        let mean = weighted_mean(&vectors).expect("a direction");

        let first = mean.first().copied().expect("two components");
        let second = mean.last().copied().expect("two components");
        assert!(
            close(second, 3.0 * first),
            "three times the weight: {mean:?}"
        );
        let norm = dot(&mean, &mean).expect("one length").sqrt();
        assert!(close(norm, 1.0), "unit length: {norm}");
    }
}
