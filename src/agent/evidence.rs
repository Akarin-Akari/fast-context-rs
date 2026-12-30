use super::{Tools, Value, repair};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
struct Hit {
    read: bool,
    patterns: BTreeSet<String>,
    ranges: Vec<(u64, u64)>,
}
impl Hit {
    fn add(&mut self, span: Option<(u64, u64)>) {
        if let Some((a, b)) = span
            && a > 0
            && b >= a
            && self.ranges.len() < 8
            && !self.ranges.contains(&(a, b))
        {
            self.ranges.push((a, b));
        }
    }
}

#[derive(Default)]
pub(super) struct Evidence(BTreeMap<String, Hit>);

impl Evidence {
    // Collect only actual local results, never the prompt, repo map or embedded source paths.
    pub(super) fn record(&mut self, cmd: &Value, output: &str) {
        match cmd["type"].as_str() {
            Some("readfile") => {
                let Some(path) = cmd["file"].as_str() else {
                    return;
                };
                let mut lines = output
                    .lines()
                    .filter_map(|row| row.split_once(':')?.0.parse::<u64>().ok());
                if let Some(first) = lines.next() {
                    let hit = self.0.entry(path.into()).or_default();
                    hit.read = true;
                    hit.add(Some((first, lines.next_back().unwrap_or(first))));
                }
            }
            Some("rg") => {
                let Some(pattern) = cmd["pattern"].as_str() else {
                    return;
                };
                for row in output.lines().take(500) {
                    let Some((file, tail)) = row.split_once(':') else {
                        continue;
                    };
                    let (path, n) = if file.starts_with("/codebase/") {
                        let Some((n, _)) = tail.split_once(':') else {
                            continue;
                        };
                        (file, n)
                    } else {
                        (cmd["path"].as_str().unwrap_or(""), file)
                    };
                    if let Ok(line) = n.parse::<u64>()
                        && path.len() < 4096
                        && !path.is_empty()
                    {
                        let hit = self.0.entry(path.into()).or_default();
                        hit.patterns.insert(pattern.chars().take(256).collect());
                        hit.add(Some((line, line)));
                    }
                }
            }
            _ => {}
        }
    }

    #[cfg(test)]
    pub(super) fn recover(
        self,
        tools: &Tools,
        raw: &str,
        patterns: &mut Vec<String>,
        max: u64,
    ) -> Option<String> {
        self.recover_with_history(tools, raw, "", patterns, max)
    }

    pub(super) fn recover_with_history(
        self,
        tools: &Tools,
        raw: &str,
        history: &str,
        patterns: &mut Vec<String>,
        max: u64,
    ) -> Option<String> {
        let mut files = Vec::<(std::path::PathBuf, Hit)>::new();
        // 1. 优先从本次回答文本中宽松提取明确引用的文件。
        for (name, range) in repair::loose(raw, patterns) {
            let Some(path) = tools.answer_path(&name) else {
                continue;
            };
            if let Some((_, h)) = files.iter_mut().find(|(p, _)| p == &path) {
                h.add(range)
            } else {
                let mut h = Hit::default();
                h.add(range);
                files.push((path, h));
            }
            if files.len() >= max as usize {
                break;
            }
        }
        // 2. 从本地真实执行证据中恢复：高置信（读过或 ≥2 正则命中）优先；
        //    若没有高置信结果，再放宽到 1 个正则命中的文件，避免超时/乱码时直接丢空结果。
        if files.is_empty() {
            let all = self.0.into_iter().collect::<Vec<_>>();
            let has_strong = all.iter().any(|(_, h)| h.read || h.patterns.len() >= 2);
            let mut candidates = all
                .into_iter()
                .filter(|(_, h)| !has_strong || h.read || h.patterns.len() >= 2)
                .collect::<Vec<_>>();
            candidates.sort_by_key(|(_, h)| {
                std::cmp::Reverse((h.read, h.patterns.len(), h.ranges.len()))
            });
            for (name, h) in candidates {
                if let Some(path) = tools.answer_path(&name)
                    && !files.iter().any(|(p, _)| p == &path)
                {
                    files.push((path, h));
                    if files.len() >= max as usize {
                        break;
                    }
                }
            }
        }
        // 3. 仍然为空时，对齐 Node salvageSearchEvidence，从对话历史中宽松提取真实存在的文件路径。
        if files.is_empty() && !history.is_empty() {
            for (name, range) in repair::loose(history, patterns) {
                let Some(path) = tools.answer_path(&name) else {
                    continue;
                };
                if let Some((_, h)) = files.iter_mut().find(|(p, _)| p == &path) {
                    h.add(range)
                } else {
                    let mut h = Hit::default();
                    h.add(range);
                    files.push((path, h));
                }
                if files.len() >= max as usize {
                    break;
                }
            }
        }
        if files.is_empty() {
            return None;
        }
        Some(super::render(
            files
                .into_iter()
                .map(|(path, hit)| {
                    let spans = hit
                        .ranges
                        .iter()
                        .map(|(a, b)| format!("L{a}-{b}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("{} ({spans})", path.display())
                })
                .collect(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    #[test]
    fn node_loose_evidence() {
        let data: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/repair.json")).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("orchestrator.py"), "pass").unwrap();
        let tools = Tools::new(tmp.path()).unwrap();
        for row in data["raw"].as_array().unwrap() {
            let mut patterns = vec![];
            let out =
                Evidence::default().recover(&tools, row[0].as_str().unwrap(), &mut patterns, 10);
            let expected = row[1].as_array().unwrap();
            assert_eq!(out.is_some(), !expected.is_empty());
            if let Some(out) = out {
                assert!(out.starts_with(&format!("Found {} relevant files.", expected.len())));
                for hit in expected {
                    let path = hit[0].as_str().unwrap();
                    assert!(out.contains(path));
                    for span in hit[1].as_array().unwrap() {
                        assert!(out.contains(&format!("L{}-{}", span[0], span[1])));
                    }
                }
            }
            assert_eq!(json!(patterns), row[2]);
        }
    }

    #[tokio::test]
    async fn dispatch_case_and_negative_controls() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("orchestrator.py"),
            "EventHandler\norchestrator.dispatching\n",
        )
        .unwrap();
        fs::write(tmp.path().join("other.py"), "EventHandler\n").unwrap();
        let tools = Tools::new(tmp.path()).unwrap();
        let cmds = json!({
            "command1":{"type":"rg","pattern":"EventHandler","path":"/codebase"},
            "command2":{"type":"rg","pattern":"dispatch","path":"/codebase"},
            "command3":{"type":"readfile","file":"/codebase/missing.py"}
        });
        let mut e = Evidence::default();
        let actual = tools.batch_observed(&cmds, |c, r| e.record(c, r)).await;
        assert_eq!(actual, tools.batch(&cmds).await);
        let out = e.recover(&tools, "", &mut vec![], 10).unwrap();
        assert!(out.contains("orchestrator.py (L1-1, L2-2)"));
        assert!(!out.contains("other.py") && !out.contains("missing.py"));
        let mut e = Evidence::default();
        e.record(&cmds["command1"], "(no matches)");
        assert!(e.recover(&tools, "no results", &mut vec![], 10).is_none());
        let scoped = tools.with_exclusions(&["other.py".into()]);
        assert!(
            Evidence::default()
                .recover(&scoped, "/codebase/other.py", &mut vec![], 10)
                .is_none()
        );
    }
}
