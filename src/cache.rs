use crate::agent::env_num;
use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};
struct Item {
    key: (u64, String),
    created: Instant,
    text: String,
}
static RESULTS: Mutex<VecDeque<Item>> = Mutex::new(VecDeque::new());
pub fn enabled() -> bool {
    !matches!(
        std::env::var("FC_CACHE_DISABLED")
            .unwrap_or_default()
            .to_lowercase()
            .as_str(),
        "1" | "true" | "on" | "yes"
    ) && std::env::var("FC_CACHE_TTL_MS")
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(300000)
        > 0
}
pub fn lookup(key: &(u64, String)) -> Option<String> {
    let ttl = Duration::from_millis(env_num("FC_CACHE_TTL_MS", 300000, 0, u64::MAX));
    let mut items = RESULTS.lock().ok()?;
    items.retain(|i| i.created.elapsed() < ttl);
    items
        .iter()
        .find(|i| i.key == *key)
        .map(|i| format!("{}, cache_hit=true", i.text))
}
pub fn insert(key: (u64, String), text: String) {
    let Ok(mut items) = RESULTS.lock() else {
        return;
    };
    items.retain(|i| i.key != key);
    let max = env_num("FC_CACHE_MAX_ENTRIES", 200, 1, 100000) as usize;
    while items.len() >= max {
        items.pop_front();
    }
    items.push_back(Item {
        key,
        created: Instant::now(),
        text,
    })
}
