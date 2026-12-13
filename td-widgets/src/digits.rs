/// A number's decimal digits as characters, without allocating.
pub(crate) struct Digits {
    value: usize,
    divisor: usize,
}
impl Digits {
    pub(crate) fn new(value: usize) -> Self {
        let mut divisor = 1;
        while value / divisor >= 10 {
            divisor *= 10;
        }
        Self { value, divisor }
    }
}
impl Iterator for Digits {
    type Item = char;
    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.divisor.checked_ilog10().map_or(0, |n| n as usize + 1);
        (remaining, Some(remaining))
    }
    fn next(&mut self) -> Option<char> {
        if self.divisor == 0 {
            return None;
        }
        let digit = (self.value / self.divisor) % 10;
        self.divisor /= 10;
        char::from_digit(digit as u32, 10)
    }
}

impl ExactSizeIterator for Digits {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_width_tracks_the_remaining_digits() {
        for number in [0, 1, 9, 10, 99, 100, 1001, usize::MAX] {
            let mut digits = Digits::new(number);
            let expected = number.to_string();
            for (index, digit) in expected.chars().enumerate() {
                assert_eq!(digits.len(), expected.len() - index);
                assert_eq!(digits.next(), Some(digit));
            }
            assert_eq!(digits.len(), 0);
            assert_eq!(digits.next(), None);
        }
    }
}
