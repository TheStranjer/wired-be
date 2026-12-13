//! Scaling vectors to unit length.

use candle_core::Tensor;

/// The rows of a `(batch, width)` tensor, each scaled to unit length.
pub(super) fn unit_rows(rows: &Tensor) -> candle_core::Result<Tensor> {
    let norms = rows.sqr()?.sum_keepdim(1)?.sqrt()?;
    rows.broadcast_div(&norms)
}

#[cfg(test)]
mod tests {
    use candle_core::Device;

    use super::*;

    /// Each row is scaled by its own length.
    #[test]
    fn each_row_gets_length_one() {
        let rows = Tensor::new(&[[3.0_f32, 4.0], [0.0, 2.0]], &Device::Cpu).expect("tensor");
        let scaled = unit_rows(&rows)
            .and_then(|unit| unit.to_vec2::<f32>())
            .expect("unit rows");
        let expected = [[0.6_f32, 0.8], [0.0, 1.0]];
        for (row, want) in scaled.iter().zip(expected) {
            for (got, value) in row.iter().zip(want) {
                assert!((got - value).abs() <= 1e-6, "{got} vs {value}");
            }
        }
        assert_eq!(scaled.len(), 2, "both rows");
    }
}
