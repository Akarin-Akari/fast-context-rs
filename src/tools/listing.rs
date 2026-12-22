use super::*;
use chrono::{DateTime, Local};
use globset::GlobBuilder;

impl Tools {
    pub(super) fn names(&self, p: &Path, all: bool) -> io::Result<Vec<String>> {
        if self.prune && p.ends_with(".git") {
            return Ok(Vec::new());
        }
        let mut names = self
            .dir
            .read_dir(p)?
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|s| all || !s.starts_with('.'))
            .filter(|name| !self.excluded(&p.join(name)))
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
        let scoped = self.clone().with_exclusions(exclude);
        let mut text = String::from("/codebase");
        scoped.map_level(Path::new("."), depth, "", 64 * 1024, &mut text)?;
        Ok((text, depth))
    }

    // Reserve space for siblings so a wide first subtree cannot consume the map.
    fn map_level(
        &self,
        base: &Path,
        depth: u64,
        prefix: &str,
        end: usize,
        out: &mut String,
    ) -> io::Result<()> {
        if depth == 0 {
            return Ok(());
        }
        let names = self.names(base, false)?;
        let count = names.len();
        for (i, name) in names.into_iter().enumerate() {
            let remaining = count - i;
            let room = end.saturating_sub(out.len());
            if room < 512 && remaining > 1 {
                let note = format!("\n{prefix}└── … ({remaining} more)");
                if note.len() <= room {
                    out.push_str(&note);
                }
                break;
            }
            let mut path = base.join(&name);
            let mut label = name;
            let dir = self.dir.symlink_metadata(&path).is_ok_and(|m| m.is_dir());
            // Bound additional reads, even for artificially deep single-child trees.
            for _ in 0..12 {
                if !dir || label.len() > 384 {
                    break;
                }
                let Ok(children) = self.names(&path, false) else {
                    break;
                };
                let [child] = children.as_slice() else { break };
                let next = path.join(child);
                if !self.dir.symlink_metadata(&next).is_ok_and(|m| m.is_dir()) {
                    break;
                }
                path = next;
                label.push('/');
                label.push_str(child);
            }
            let last = remaining == 1;
            let line = format!("\n{prefix}{}{label}", if last { "└── " } else { "├── " });
            if line.len() > room {
                break;
            }
            out.push_str(&line);
            if dir && depth > 1 {
                let share = (end - out.len()) / remaining;
                if share > 64 {
                    let pad = format!("{prefix}{}", if last { "    " } else { "│   " });
                    self.map_level(&path, depth - 1, &pad, out.len() + share, out)?;
                }
            }
        }
        Ok(())
    }
}

impl Tools {
    // Keep cache invalidation bounded and never follow directory links.
    pub fn fingerprint(&self) -> Option<u64> {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hash = DefaultHasher::new();
        self.root.hash(&mut hash);
        // Mix lightweight git state when present so large repos still invalidate on commits/staging.
        for git_file in [".git/HEAD", ".git/index"] {
            if let Ok(meta) = self.dir.metadata(git_file) {
                git_file.hash(&mut hash);
                meta.len().hash(&mut hash);
                meta.modified().ok().hash(&mut hash);
            }
        }
        let mut stack = vec![PathBuf::from(".")];
        let mut files = 0usize;
        let mut truncated = false;
        'walk: while let Some(base) = stack.pop() {
            let mut entries = self
                .dir
                .read_dir(&base)
                .ok()?
                .collect::<Result<Vec<_>, _>>()
                .ok()?;
            entries.sort_by_cached_key(|entry| entry.file_name());
            for entry in entries {
                let name = entry.file_name();
                let path = base.join(&name);
                if (self.prune && name == ".git") || self.excluded(&path) {
                    continue;
                }
                // Use the parent handle for metadata instead of reopening every ancestor.
                let meta = entry.metadata().ok()?;
                if meta.is_dir() {
                    stack.push(path);
                } else if meta.is_file() {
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
