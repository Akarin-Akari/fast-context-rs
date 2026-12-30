use super::*;
use chrono::{DateTime, Local};
use globset::GlobBuilder;

const MAX_TREE_BYTES: usize = 250 * 1024;

impl Tools {
    pub(super) fn names(&self, p: &Path, all: bool) -> io::Result<Vec<String>> {
        self.names_with_prune(p, all, false)
    }
    fn names_with_prune(&self, p: &Path, all: bool, apply_prune: bool) -> io::Result<Vec<String>> {
        if apply_prune && self.prune && p.ends_with(".git") {
            return Ok(Vec::new());
        }
        let mut names = fs::read_dir(self.full(p))?
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|s| all || !s.starts_with('.'))
            .filter(|name| !(apply_prune && self.pruned_name(name)))
            .filter(|name| !self.excluded(&p.join(name)))
            .collect::<Vec<_>>();
        names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        Ok(names)
    }
    /// 与 Node 的 readdirSync 一致，保留目录项文件类型，避免在 Windows 上逐项再调 stat。
    fn entries_with_type(&self, p: &Path, all: bool, apply_prune: bool) -> io::Result<Vec<(String, bool)>> {
        if apply_prune && self.prune && p.ends_with(".git") {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(self.full(p))?.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if (!all && name.starts_with('.'))
                || (apply_prune && self.pruned_name(&name))
                || self.excluded(&p.join(&name))
            {
                continue;
            }
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            out.push((name, is_dir));
        }
        out.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
        Ok(out)
    }
    pub(super) fn ls(&self, p: &Path, c: &Value) -> io::Result<String> {
        let names = self.names(p, c["all"] == true)?;
        if c["long_format"] != true {
            return Ok(self.trim(&names.join("\n")));
        }
        let full = self.full(p);
        let mut lines = vec![format!("total {}", names.len())];
        for name in names.into_iter().take(self.lines) {
            let row = fs::metadata(full.join(&name))
                .and_then(|m| {
                    let date = DateTime::<Local>::from(m.modified()?);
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
        let mut stack = vec![(p.to_owned(), String::new(), 0, true, true)];
        while let Some((path, mut prefix, level, last, is_dir)) = stack.pop() {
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
            if level >= depth || !is_dir {
                continue;
            }
            for (i, (name, child_dir)) in self
                .entries_with_type(&path, false, false)?
                .into_iter()
                .rev()
                .enumerate()
            {
                stack.push((path.join(name), prefix.clone(), level + 1, i == 0, child_dir));
            }
        }
        Ok(self.trim(&rows.join("\n")))
    }
    pub(super) fn glob(&self, base: &Path, pattern: &str, c: &Value) -> Result<String, String> {
        let g = GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .map_err(|e| format!("invalid glob pattern '{pattern}': {e}"))?;
        let matcher = g.compile_matcher();
        let mut matches = Vec::new();
        let mut stack = vec![PathBuf::new()];
        let is_recursive = pattern.contains("**");
        while let Some(rel) = stack.pop() {
            let path = base.join(&rel);
            let full = self.full(&path);
            let Ok(meta) = fs::symlink_metadata(&full) else {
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
                if !is_recursive || name.to_string_lossy().starts_with('.') {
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
        Ok(if matches.is_empty() {
            "(no matches)".into()
        } else {
            matches.join("\n")
        })
    }
}
impl Tools {
    pub fn answer_path(&self, input: &str) -> Option<PathBuf> {
        let p = self.resolve(input).ok()?;
        let full = self.full(&p);
        fs::metadata(&full).ok()?.is_file().then_some(full)
    }
    /// 与 Node 原版一致：250 KiB 预算，超限时逐级降深度重试；仍超限则回退到顶层 ls。
    pub fn repo_map(&self, depth: u64, exclude: &[String]) -> io::Result<(String, u64)> {
        let scoped = self.clone().with_exclusions(exclude);
        for level in (1..=depth).rev() {
            let mut text = String::from("/codebase");
            let fits = scoped.map_level(Path::new("."), level, "", MAX_TREE_BYTES, &mut text)?;
            if fits && text.len() <= MAX_TREE_BYTES {
                return Ok((text, level));
            }
        }
        // Ultimate fallback: top-level ls capped at MAX_TREE_BYTES.
        let mut text = String::from("/codebase");
        let entries = scoped.names_with_prune(Path::new("."), false, true)?;
        let count = entries.len();
        for (i, name) in entries.into_iter().enumerate() {
            let line = format!("\n├── {name}");
            if text.len() + line.len() > MAX_TREE_BYTES {
                let remaining = count - i;
                let note = format!("\n└── … ({remaining} more)");
                if text.len() + note.len() <= MAX_TREE_BYTES {
                    text.push_str(&note);
                }
                break;
            }
            text.push_str(&line);
        }
        Ok((text, 0))
    }

    // Return false as soon as the output would exceed the byte budget so caller falls back to depth - 1.
    fn map_level(
        &self,
        base: &Path,
        depth: u64,
        prefix: &str,
        limit: usize,
        out: &mut String,
    ) -> io::Result<bool> {
        if depth == 0 {
            return Ok(true);
        }
        let entries = self.entries_with_type(base, false, true)?;
        let count = entries.len();
        for (i, (name, is_dir)) in entries.into_iter().enumerate() {
            let remaining = count - i;
            let mut path = base.join(&name);
            let mut label = name;
            // Compact single-child directory chains to preserve depth budget.
            for _ in 0..12 {
                if !is_dir || label.len() > 384 {
                    break;
                }
                let Ok(children) = self.entries_with_type(&path, false, true) else {
                    break;
                };
                let [(child, true)] = children.as_slice() else {
                    break;
                };
                path = path.join(child);
                label.push('/');
                label.push_str(child);
            }
            let last = remaining == 1;
            let line = format!("\n{prefix}{}{label}", if last { "└── " } else { "├── " });
            if out.len() + line.len() > limit {
                return Ok(false);
            }
            out.push_str(&line);
            if is_dir && depth > 1 {
                let pad = format!("{prefix}{}", if last { "    " } else { "│   " });
                if !self.map_level(&path, depth - 1, &pad, limit, out)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

impl Tools {
    // Keep cache invalidation bounded, skip unreadable entries instead of failing the whole stamp.
    pub fn fingerprint(&self) -> Option<u64> {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hash = DefaultHasher::new();
        self.root.hash(&mut hash);
        // Mix lightweight git state when present so large repos still invalidate on commits/staging.
        for git_file in [".git/HEAD", ".git/index"] {
            if let Ok(meta) = fs::metadata(self.root.join(git_file)) {
                git_file.hash(&mut hash);
                meta.len().hash(&mut hash);
                meta.modified().ok().hash(&mut hash);
            }
        }
        let mut stack = vec![PathBuf::from(".")];
        let mut files = 0usize;
        let mut truncated = false;
        'walk: while let Some(base) = stack.pop() {
            let Ok(rd) = fs::read_dir(self.full(&base)) else {
                continue;
            };
            let mut entries: Vec<_> = rd.flatten().collect();
            entries.sort_by_cached_key(|entry| entry.file_name());
            for entry in entries {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                let path = base.join(&name);
                if self.pruned_name(&name_str) || self.excluded(&path) {
                    continue;
                }
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_dir() {
                    stack.push(path);
                } else if ft.is_file() {
                    let Ok(meta) = entry.metadata() else {
                        continue;
                    };
                    path.hash(&mut hash);
                    meta.len().hash(&mut hash);
                    meta.modified().ok().hash(&mut hash);
                    files += 1;
                    if files >= 5000 {
                        truncated = true;
                        break 'walk;
                    }
                }
            }
        }
        truncated.hash(&mut hash);
        Some(hash.finish())
    }
}
