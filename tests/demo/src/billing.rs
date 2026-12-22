pub fn discount(cents: u64) -> u64 {
    cents.saturating_sub(cents / 10)
}
