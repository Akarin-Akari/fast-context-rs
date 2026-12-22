mod billing;
pub fn checkout(cents: u64) -> u64 {
    billing::discount(cents)
}
