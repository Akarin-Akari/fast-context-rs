use fast_context_mcp_rs::Tools;
use serde_json::json;
use std::{path::Path, time::Instant};
#[tokio::main(flavor = "current_thread")]
async fn main() {
    let root = std::env::args().nth(1).unwrap();
    let t = Tools::new(Path::new(&root)).unwrap();
    for _ in 0..3 {
        let start = Instant::now();
        let (map, _) = t.repo_map(3, &[]).unwrap();
        let tree = start.elapsed();
        std::hint::black_box(t.fingerprint());
        let stamp = start.elapsed();
        let files = t
            .execute(
                json!({"type":"glob","path":"/codebase","pattern":"**/CaptchaController.java"}),
            )
            .await;
        println!(
            "map_bytes={} map={:?} fingerprint={:?} glob={:?} hits={}",
            map.len(),
            tree,
            stamp - tree,
            start.elapsed() - stamp,
            files
                .lines()
                .filter(|s| s.ends_with("/CaptchaController.java"))
                .count()
        );
    }
}
