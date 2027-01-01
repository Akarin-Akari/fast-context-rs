use super::*;
use chrono::{DateTime, Local};
use globset::GlobBuilder;
use ignore::gitignore::Gitignore;

const MAX_TREE_BYTES: usize = 250 * 1024;

#[derive(Clone, Debug)]
struct DirEntryInfo {
    name: String,
    is_dir: bool,
    omitted: bool,
    canonical_dir: Option<PathBuf>,
}

impl Tools {
    /// 安全解析目录项类型：普通项零额外 stat；符号链接仅在目标落在仓库内且未成环时跟随。
    fn resolve_entry_kind(
        &self,
        full_path: &Path,
        ft: fs::FileType,
        ancestors: &[PathBuf],
    ) -> Option<(bool, Option<PathBuf>)> {
        if !ft.is_symlink() {
            return Some((ft.is_dir(), None));
        }
        let real = fs::canonicalize(full_path).ok()?;
        if !real.starts_with(&self.canonical_root) {
            return None;
        }
        let meta = fs::metadata(&real).ok()?;
        if meta.is_dir() {
            if ancestors.iter().any(|a| a == &real) {
                return None;
            }
            return Some((true, Some(real)));
        }
        Some((false, None))
    }

    pub(super) fn names(&self, p: &Path, all: bool) -> io::Result<Vec<String>> {
        self.names_with_prune(p, all, false)
    }
    fn names_with_prune(&self, p: &Path, all: bool, apply_prune: bool) -> io::Result<Vec<String>> {
        if apply_prune && p.ends_with(".git") {
            return Ok(Vec::new());
        }
        let mut names = fs::read_dir(self.full(p))?
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|s| all || !s.starts_with('.'))
            .filter(|name| !(apply_prune && name == ".git"))
            .filter(|name| !self.excluded(&p.join(name)))
            .collect::<Vec<_>>();
        names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
        Ok(names)
    }
    fn is_ignored_by_rules(rules: &[Gitignore], rel: &Path, is_dir: bool) -> bool {
        let clean = rel.strip_prefix(".").unwrap_or(rel);
        rules
            .iter()
            .rev()
            .map(|r| r.matched(clean, is_dir))
            .find(|m| !m.is_none())
            .is_some_and(|m| m.is_ignore())
    }
    /// 与 Node 的 readdirSync 一致，保留目录项文件类型并安全支持仓内符号链接。
    fn entries_with_type(
        &self,
        p: &Path,
        all: bool,
        apply_prune: bool,
        use_gitignore: bool,
        rules: &[Gitignore],
        ancestors: &[PathBuf],
    ) -> io::Result<Vec<DirEntryInfo>> {
        if apply_prune && p.ends_with(".git") {
            return Ok(Vec::new());
        }
        let full_base = self.full(p);
        let mut out = Vec::new();
        for entry in fs::read_dir(&full_base)?.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let rel = p.join(&name);
            if (!all && name.starts_with('.'))
                || (apply_prune && name == ".git")
                || self.excluded(&rel)
            {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let Some((is_dir, canonical_dir)) =
                self.resolve_entry_kind(&full_base.join(&name), ft, ancestors)
            else {
                continue;
            };
            let omitted = if apply_prune && self.prune && is_dir {
                if use_gitignore {
                    Self::is_ignored_by_rules(rules, &rel, true)
                } else {
                    self.pruned_name(&name)
                }
            } else {
                false
            };
            out.push(DirEntryInfo {
                name,
                is_dir,
                omitted,
                canonical_dir,
            });
        }
        out.sort_by(|a, b| a.name.encode_utf16().cmp(b.name.encode_utf16()));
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
        let root_canon =
            fs::canonicalize(self.full(p)).unwrap_or_else(|_| self.canonical_root.clone());
        let mut stack = vec![(p.to_owned(), String::new(), 0, true, true, vec![root_canon])];
        while let Some((path, mut prefix, level, last, is_dir, ancestors)) = stack.pop() {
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
            for (i, entry) in self
                .entries_with_type(&path, false, false, false, &[], &ancestors)?
                .into_iter()
                .rev()
                .enumerate()
            {
                let mut child_ancestors = ancestors.clone();
                if let Some(canon) = entry.canonical_dir {
                    child_ancestors.push(canon);
                }
                stack.push((
                    path.join(entry.name),
                    prefix.clone(),
                    level + 1,
                    i == 0,
                    entry.is_dir,
                    child_ancestors,
                ));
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
        let root_canon =
            fs::canonicalize(self.full(base)).unwrap_or_else(|_| self.canonical_root.clone());
        let mut stack = vec![(PathBuf::new(), vec![root_canon])];
        let is_recursive = pattern.contains("**");
        while let Some((rel, ancestors)) = stack.pop() {
            let path = base.join(&rel);
            let full = self.full(&path);
            let Ok(sym_meta) = fs::symlink_metadata(&full) else {
                continue;
            };
            let (is_dir, is_file, next_canon) = if sym_meta.is_symlink() {
                let Ok(real) = fs::canonicalize(&full) else {
                    continue;
                };
                if !real.starts_with(&self.canonical_root) {
                    continue;
                }
                let Ok(target_meta) = fs::metadata(&real) else {
                    continue;
                };
                if target_meta.is_dir() && ancestors.iter().any(|a| a == &real) {
                    continue;
                }
                (
                    target_meta.is_dir(),
                    target_meta.is_file(),
                    target_meta.is_dir().then_some(real),
                )
            } else {
                (sym_meta.is_dir(), sym_meta.is_file(), None)
            };
            if let Some(name) = rel.file_name() {
                if matcher.is_match(&rel) || matcher.is_match(Path::new(name)) {
                    if (c["type_filter"] == "file" && !is_file)
                        || (c["type_filter"] == "directory" && !is_dir)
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
            if is_dir {
                let mut child_ancestors = ancestors;
                if let Some(canon) = next_canon {
                    child_ancestors.push(canon);
                }
                for name in self
                    .names(&path, true)
                    .unwrap_or_default()
                    .into_iter()
                    .rev()
                {
                    stack.push((rel.join(name), child_ancestors.clone()))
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
        let map = self.repo_map_with_stats(depth, exclude)?;
        Ok((map.text, map.depth))
    }

    pub fn repo_map_with_stats(&self, depth: u64, exclude: &[String]) -> io::Result<RepoMap> {
        let scoped = self.clone().with_exclusions(exclude);
        let use_gitignore = scoped.prune && scoped.has_git() && scoped.has_root_ignore_file();
        let base_ancestors = vec![scoped.canonical_root.clone()];
        for level in (1..=depth).rev() {
            let mut text = String::from("/codebase");
            let mut omitted_dirs = 0usize;
            let mut rules = Vec::new();
            let fits = scoped.map_level(
                Path::new("."),
                level,
                "",
                MAX_TREE_BYTES,
                use_gitignore,
                &mut rules,
                &base_ancestors,
                &mut omitted_dirs,
                &mut text,
            )?;
            if fits && text.len() <= MAX_TREE_BYTES {
                return Ok(RepoMap {
                    text,
                    depth: level,
                    omitted_dirs,
                });
            }
        }
        // Ultimate fallback: top-level ls capped at MAX_TREE_BYTES.
        let mut text = String::from("/codebase");
        let mut omitted_dirs = 0usize;
        let rules = if use_gitignore {
            vec![scoped.rules(Path::new("."))]
        } else {
            Vec::new()
        };
        let entries = scoped.entries_with_type(
            Path::new("."),
            false,
            true,
            use_gitignore,
            &rules,
            &base_ancestors,
        )?;
        let count = entries.len();
        for (i, entry) in entries.into_iter().enumerate() {
            let label = if entry.omitted {
                omitted_dirs += 1;
                format!("{}/ (omitted)", entry.name)
            } else {
                entry.name
            };
            let line = format!("\n├── {label}");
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
        Ok(RepoMap {
            text,
            depth: 0,
            omitted_dirs,
        })
    }

    // Return false as soon as the output would exceed the byte budget so caller falls back to depth - 1.
    #[allow(clippy::too_many_arguments)]
    fn map_level(
        &self,
        base: &Path,
        depth: u64,
        prefix: &str,
        limit: usize,
        use_gitignore: bool,
        rules: &mut Vec<Gitignore>,
        ancestors: &[PathBuf],
        omitted_dirs: &mut usize,
        out: &mut String,
    ) -> io::Result<bool> {
        if depth == 0 {
            return Ok(true);
        }
        let saved_rules = rules.len();
        if use_gitignore {
            rules.push(self.rules(base));
        }
        let entries = self.entries_with_type(base, false, true, use_gitignore, rules, ancestors)?;
        let count = entries.len();
        for (i, entry) in entries.into_iter().enumerate() {
            let remaining = count - i;
            let mut path = base.join(&entry.name);
            let mut label = if entry.omitted {
                *omitted_dirs += 1;
                format!("{}/ (omitted)", entry.name)
            } else {
                entry.name
            };
            let mut child_ancestors = ancestors.to_vec();
            if let Some(canon) = entry.canonical_dir {
                child_ancestors.push(canon);
            }
            // Compact single-child directory chains to preserve depth budget (skip omitted stubs).
            let chain_rules_start = rules.len();
            if entry.is_dir && !entry.omitted {
                for _ in 0..12 {
                    if label.len() > 384 {
                        break;
                    }
                    if use_gitignore {
                        rules.push(self.rules(&path));
                    }
                    let Ok(children) = self.entries_with_type(
                        &path,
                        false,
                        true,
                        use_gitignore,
                        rules,
                        &child_ancestors,
                    ) else {
                        break;
                    };
                    let [child] = children.as_slice() else {
                        break;
                    };
                    if !child.is_dir || child.omitted {
                        break;
                    }
                    path = path.join(&child.name);
                    label.push('/');
                    label.push_str(&child.name);
                    if let Some(canon) = &child.canonical_dir {
                        child_ancestors.push(canon.clone());
                    }
                }
            }
            let last = remaining == 1;
            let line = format!("\n{prefix}{}{label}", if last { "└── " } else { "├── " });
            if out.len() + line.len() > limit {
                rules.truncate(saved_rules);
                return Ok(false);
            }
            out.push_str(&line);
            if entry.is_dir && !entry.omitted && depth > 1 {
                let pad = format!("{prefix}{}", if last { "    " } else { "│   " });
                if !self.map_level(
                    &path,
                    depth - 1,
                    &pad,
                    limit,
                    use_gitignore,
                    rules,
                    &child_ancestors,
                    omitted_dirs,
                    out,
                )? {
                    rules.truncate(saved_rules);
                    return Ok(false);
                }
            }
            rules.truncate(chain_rules_start);
        }
        rules.truncate(saved_rules);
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
        let use_gitignore = self.prune && self.has_git() && self.has_root_ignore_file();
        let mut rules = Vec::new();
        let mut stack = vec![(PathBuf::from("."), 0usize)];
        let mut files = 0usize;
        let mut truncated = false;
        'walk: while let Some((base, depth)) = stack.pop() {
            rules.truncate(depth);
            if use_gitignore {
                rules.push(self.rules(&base));
            }
            let Ok(rd) = fs::read_dir(self.full(&base)) else {
                continue;
            };
            let mut entries: Vec<_> = rd.flatten().collect();
            entries.sort_by_cached_key(|entry| entry.file_name());
            for entry in entries {
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                let path = base.join(&name);
                if name_str == ".git" || self.excluded(&path) {
                    continue;
                }
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_dir() {
                    let ignored = if !self.prune {
                        false
                    } else if use_gitignore {
                        Self::is_ignored_by_rules(&rules, &path, true)
                    } else {
                        self.pruned_name(&name_str)
                    };
                    if ignored {
                        continue;
                    }
                    stack.push((path, depth + 1));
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
