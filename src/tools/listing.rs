use super::*;
use chrono::{DateTime, Local};
use globset::GlobBuilder;

impl Tools {
    pub(super) fn names(&self, p: &Path, all: bool) -> io::Result<Vec<String>> {
        let mut names = self
            .dir
            .read_dir(p)?
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|s| all || !s.starts_with('.'))
            .collect::<Vec<_>>();
        names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        Ok(names)
    }
    pub(super) fn ls(&self, p: &Path, c: &Value) -> io::Result<String> {
        let names = self.names(p, c["all"] == true)?;
        if c["long_format"] != true {
            return Ok(self.trim(&names.join("\n")));
        }
        let mut lines = vec![format!("total {}", names.len())];
        for name in names.into_iter().take(self.lines) {
            let row = self
                .dir
                .metadata(p.join(&name))
                .and_then(|m| {
                    let date = DateTime::<Local>::from(m.modified()?.into_std());
                    let kind = if m.is_dir() { 'd' } else { '-' };
                    Ok(format!(
                        "{kind}rwxr-xr-x  1 user  staff {:8} {} {name}",
                        m.len(),
                        date.format("%b %e %H:%M")
                    ))
                })
                .unwrap_or_else(|_| format!("?---------  ? ?     ?        ? ? ?     ? {name}"));
            lines.push(row);
        }
        Ok(self.trim(&lines.join("\n")))
    }
    pub(super) fn tree(&self, p: &Path, raw: &str, c: &Value) -> io::Result<String> {
        let depth = c["levels"].as_u64().filter(|n| *n > 0).unwrap_or(u64::MAX);
        let mut rows = vec![raw.replace(self.root.to_string_lossy().as_ref(), "/codebase")];
        let mut stack = vec![(p.to_owned(), String::new(), 0, true)];
        while let Some((path, mut prefix, level, last)) = stack.pop() {
            if level > 0 {
                let name = path.file_name().unwrap().to_string_lossy();
                if name.contains(".DS_Store") {
                    continue;
                }
                rows.push(format!(
                    "{prefix}{}{name}",
                    if last { "└── " } else { "├── " }
                ));
                if rows.len() > self.lines {
                    break;
                }
                prefix.push_str(if last { "    " } else { "│   " });
            }
            if level >= depth || !self.dir.symlink_metadata(&path)?.is_dir() {
                continue;
            }
            for (i, name) in self.names(&path, false)?.into_iter().rev().enumerate() {
                stack.push((path.join(name), prefix.clone(), level + 1, i == 0));
            }
        }
        Ok(self.trim(&rows.join("\n")))
    }
    pub(super) fn glob(&self, base: &Path, pattern: &str, c: &Value) -> String {
        let none = "(no matches)".to_string();
        let Ok(g) = GlobBuilder::new(pattern).literal_separator(true).build() else {
            return none;
        };
        let matcher = g.compile_matcher();
        let mut matches = Vec::new();
        let mut stack = vec![PathBuf::new()];
        while let Some(rel) = stack.pop() {
            let path = base.join(&rel);
            let Ok(meta) = self.dir.symlink_metadata(&path) else {
                continue;
            };
            if meta.is_symlink() {
                continue;
            }
            if let Some(name) = rel.file_name() {
                if matcher.is_match(&rel) || matcher.is_match(Path::new(name)) {
                    if (c["type_filter"] == "file" && !meta.is_file())
                        || (c["type_filter"] == "directory" && !meta.is_dir())
                    {
                        continue;
                    }
                    matches.push(virtual_name(&path));
                    if matches.len() == 100 {
                        break;
                    }
                }
                if !pattern.contains("**") || name.to_string_lossy().starts_with('.') {
                    continue;
                }
            }
            if meta.is_dir() {
                for name in self
                    .names(&path, true)
                    .unwrap_or_default()
                    .into_iter()
                    .rev()
                {
                    stack.push(rel.join(name))
                }
            }
        }
        matches.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        if matches.is_empty() {
            none
        } else {
            matches.join("\n")
        }
    }
}
impl Tools {
    pub fn answer_path(&self, input: &str) -> Option<PathBuf> {
        let p = self.resolve(input).ok()?;
        self.dir
            .metadata(&p)
            .ok()?
            .is_file()
            .then(|| self.root.join(p))
    }
    pub fn repo_map(&self, depth: u64, exclude: &[String]) -> io::Result<(String, u64)> {
        let filters = exclude
            .iter()
            .filter_map(|p| globset::Glob::new(p).ok().map(|g| g.compile_matcher()))
            .collect::<Vec<_>>();
        for limit in (1..=depth).rev() {
            let mut text = String::from("/codebase");
            let mut stack = vec![(PathBuf::from("."), String::new(), 0, true)];
            while let Some((path, mut prefix, n, last)) = stack.pop() {
                if n > 0 {
                    text.push_str(&format!(
                        "\n{prefix}{}{}",
                        if last { "└── " } else { "├── " },
                        path.file_name().unwrap().to_string_lossy()
                    ));
                    if text.len() > 250 * 1024 {
                        break;
                    }
                    prefix.push_str(if last { "    " } else { "│   " });
                }
                if n >= limit || !self.dir.symlink_metadata(&path)?.is_dir() {
                    continue;
                }
                for (i, name) in self
                    .names(&path, false)?
                    .into_iter()
                    .rev()
                    .filter(|name| {
                        !filters.iter().any(|g| {
                            g.is_match(name)
                                || g.is_match(path.join(name).strip_prefix(".").unwrap())
                        })
                    })
                    .enumerate()
                {
                    stack.push((path.join(name), prefix.clone(), n + 1, i == 0))
                }
            }
            if text.len() <= 250 * 1024 || limit == 1 {
                return Ok((text, limit));
            }
        }
        Ok(("/codebase".to_owned(), 1))
    }
}

impl Tools {
    // Keep cache invalidation bounded and never follow directory links.
    pub fn fingerprint(&self) -> u64 {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hash = DefaultHasher::new();
        self.root.hash(&mut hash);
        let mut stack = vec![PathBuf::from(".")];
        let mut files = 0;
        while let Some(path) = stack.pop() {
            let Ok(meta) = self.dir.symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                if let Ok(entries) = self.names(&path, true) {
                    stack.extend(entries.into_iter().rev().map(|name| path.join(name)));
                }
            } else if meta.is_file() {
                path.hash(&mut hash);
                meta.len().hash(&mut hash);
                meta.modified().ok().hash(&mut hash);
                files += 1;
                if files >= 5000 {
                    break;
                }
            }
        }
        hash.finish()
    }
}
