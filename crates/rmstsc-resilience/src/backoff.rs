use std::time::Duration;

/// Exponential backoff with equal jitter. Pure: randomness is an argument.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Backoff {
    pub base: Duration,
    pub cap: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self { base: Duration::from_millis(250), cap: Duration::from_secs(15) }
    }
}

impl Backoff {
    /// Delay before connection attempt `attempt` (1-based). Attempt 1 is immediate.
    pub fn delay(&self, attempt: u32, jitter: f64) -> Duration {
        if attempt <= 1 {
            return Duration::ZERO;
        }
        let jitter = if jitter.is_nan() { 0.0 } else { jitter.clamp(0.0, 1.0) };
        // 2^32 * base cannot overflow a Duration for any sane base, and is far past the cap.
        let exp = (attempt - 2).min(32);
        let step = self
            .base
            .checked_mul(1u32.checked_shl(exp).unwrap_or(u32::MAX))
            .unwrap_or(self.cap)
            .min(self.cap);
        let half = step / 2;
        half + half.mul_f64(jitter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration { Duration::from_millis(n) }

    #[test] fn first_attempt_is_immediate() {
        assert_eq!(Backoff::default().delay(1, 1.0), Duration::ZERO);
    }
    #[test] fn grows_exponentially_with_equal_jitter() {
        let b = Backoff::default();
        assert_eq!(b.delay(2, 0.0), ms(125));
        assert_eq!(b.delay(2, 1.0), ms(250));
        assert_eq!(b.delay(3, 1.0), ms(500));
        assert_eq!(b.delay(5, 0.5), ms(1500));
    }
    #[test] fn is_capped() {
        let b = Backoff::default();
        assert_eq!(b.delay(8, 1.0), ms(15_000));
        assert_eq!(b.delay(8, 0.0), ms(7_500));
        assert_eq!(b.delay(u32::MAX, 1.0), ms(15_000));
    }
    #[test] fn bad_jitter_is_clamped() {
        let b = Backoff::default();
        assert_eq!(b.delay(2, 7.0), ms(250));
        assert_eq!(b.delay(2, -1.0), ms(125));
        assert_eq!(b.delay(2, f64::NAN), ms(125));
    }
    #[test] fn attempt_zero_is_treated_as_first() {
        assert_eq!(Backoff::default().delay(0, 1.0), Duration::ZERO);
    }
}
