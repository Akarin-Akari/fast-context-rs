use super::*;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{BinaryDetection, SearcherBuilder, sinks::Bytes};
use ignore::{
    gitignore::{Gitignore, GitignoreBuilder},
    overrides::OverrideBuilder,
};

impl Tools {
    fn rules(&self, base: &Path) -> Gitignore {
        let mut b = GitignoreBuilder::new(base);
        for name in [".gitignore", ".ignore", ".rgignore"] {
            let path = base.join(name);
            if !self.dir.metadata(&path).is_ok_and(|m| m.is_file()) {
                continue;
            }
            if let Ok(file) = self.dir.open(path) {
                for line in BufReader::new(file.take(1024 * 1024))
                    .lines()
                    .map_while(Result::ok)
                {
                    let _ = b.add_line(None, &line);
                }
            }
        }
        b.build().unwrap_or_else(|_| Gitignore::empty())
    }
    pub(super) fn grep(&self, p: &Path, pattern: &str, c: &Value) -> Result<String, String> {
        let matcher = RegexMatcherBuilder::new()
            .case_insensitive(c["case_sensitive"] == false)
            .line_terminator(Some(b'\n'))
            .build(pattern)
            .map_err(|e| e.to_string())?;
        let mut searcher = SearcherBuilder::new()
            .line_number(true)
            .binary_detection(BinaryDetection::quit(0))
            .heap_limit(Some(10 * 1024 * 1024))
            .build();
        let mut builder = OverrideBuilder::new(p);
        for key in ["include", "exclude"] {
            for g in c[key]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                let rule = if key == "exclude" {
                    format!("!{g}")
                } else {
                    g.to_string()
                };
                builder.add(&rule).map_err(|e| e.to_string())?;
            }
        }
        let filters = builder.build().map_err(|e| e.to_string())?;
        let mut stack = vec![(p.to_owned(), 0)];
        let mut parents = p.ancestors().skip(1).collect::<Vec<_>>();
        if p == Path::new(".") {
            parents.clear()
        }
        let mut rules = parents
            .into_iter()
            .rev()
            .map(|d| self.rules(d))
            .collect::<Vec<_>>();
        let inherited = rules.len();
        let mut output = String::new();
        let mut count = 0;
        while let Some((path, depth)) = stack.pop() {
            rules.truncate(inherited + depth);
            let Ok(m) = self.dir.symlink_metadata(&path) else {
                continue;
            };
            let dir = m.is_dir();
            if depth > 0 {
                let filter = filters.matched(&path, dir);
                if filter.is_ignore() {
                    continue;
                }
                if !filter.is_whitelist() {
                    let ignored = rules
                        .iter()
                        .rev()
                        .map(|r: &Gitignore| r.matched(&path, dir))
                        .find(|v| !v.is_none());
                    if path
                        .file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with('.'))
                        || ignored.is_some_and(|v| v.is_ignore())
                    {
                        continue;
                    }
                }
            }
            if dir {
                rules.push(self.rules(&path));
                for name in self
                    .names(&path, true)
                    .unwrap_or_default()
                    .into_iter()
                    .rev()
                {
                    stack.push((path.join(name), depth + 1));
                }
                continue;
            }
            if !m.is_file() {
                continue;
            }
            let Ok(file) = self.dir.open(&path) else {
                continue;
            };
            let prefix = if depth == 0 {
                String::new()
            } else {
                format!("{}:", virtual_name(&path))
            };
            let mut hits = 0;
            searcher
                .search_reader(
                    &matcher,
                    file,
                    Bytes(|num, line| {
                        let text =
                            String::from_utf8_lossy(line.strip_suffix(b"\n").unwrap_or(line));
                        let row = format!("{prefix}{num}:{text}")
                            .replace(self.root.to_string_lossy().as_ref(), "/codebase");
                        output.push_str(&self.trim(&row));
                        output.push('\n');
                        hits += 1;
                        count += 1;
                        Ok(hits < 50 && count < self.lines)
                    }),
                )
                .map_err(|e| e.to_string())?;
            if count >= self.lines {
                break;
            }
        }
        Ok(if output.is_empty() {
            "(no matches)".into()
        } else {
            self.trim(&output)
        })
    }
}
