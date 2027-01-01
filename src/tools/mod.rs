mod listing;
mod search;
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{self, BufRead, BufReader, Read},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Debug)]
pub struct RepoMap {
    pub text: String,
    pub depth: u64,
    pub omitted_dirs: usize,
}

#[derive(Clone)]
pub struct Tools {
    root: PathBuf,
    canonical_root: PathBuf,
    lines: usize,
    chars: usize,
    filters: Arc<Vec<globset::GlobMatcher>>,
    prune: bool,
}
fn limit(key: &str, default: usize, min: usize, max: usize) -> usize {
    std::env::var(key)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .map_or(default, |v| v.clamp(min as i64, max as i64) as usize)
}
fn virtual_name(p: &Path) -> String {
    format!(
        "/codebase/{}",
        p.strip_prefix(".")
            .unwrap_or(p)
            .to_string_lossy()
            .replace('\\', "/")
    )
}
impl Tools {
    pub fn new(root: &Path) -> io::Result<Self> {
        let root = std::path::absolute(root)?;
        let canonical_root = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        Ok(Self {
            root,
            canonical_root,
            filters: Arc::default(),
            prune: std::env::var("FC_INCLUDE_GENERATED").as_deref() != Ok("1"),
            lines: limit("FC_RESULT_MAX_LINES", 50, 1, 500),
            chars: limit("FC_LINE_MAX_CHARS", 250, 20, 10000),
        })
    }
    fn full(&self, rel: &Path) -> PathBuf {
        if rel == Path::new(".") || rel.as_os_str().is_empty() {
            self.root.clone()
        } else {
            self.root.join(rel)
        }
    }
    pub fn with_exclusions(mut self, patterns: &[String]) -> Self {
        let filters = Arc::make_mut(&mut self.filters);
        filters.extend(patterns.iter().filter_map(|p| {
            globset::Glob::new(p.trim_end_matches('/'))
                .ok()
                .map(|g| g.compile_matcher())
        }));
        self
    }
    /// 仅匹配用户显式 exclude_paths（纯字符串匹配，不做 syscall）。
    fn excluded(&self, path: &Path) -> bool {
        let Some(name) = path.file_name() else {
            return false;
        };
        let rel = path.strip_prefix(".").unwrap_or(path);
        self.filters
            .iter()
            .any(|g| g.is_match(name) || g.is_match(rel))
    }
    /// 仅用于无 .gitignore 时的 repo_map/fingerprint 兜底生成目录折叠（纯字符串匹配，不做 stat）。
    fn pruned_name(&self, name: &str) -> bool {
        self.prune
            && (matches!(
                name,
                "node_modules"
                    | "target"
                    | "dist"
                    | ".venv"
                    | "venv"
                    | "__pycache__"
                    | ".next"
                    | ".gradle"
                    | ".git"
            ) || name.starts_with(".venv-"))
    }
    /// 允许单次检索按需包含生成/依赖目录（覆盖默认折叠与 .gitignore 忽略）。
    pub fn with_include_generated(mut self, include: bool) -> Self {
        if include {
            self.prune = false;
        }
        self
    }
    pub fn include_generated(&self) -> bool {
        !self.prune
    }
    /// 仓库根目录是否存在 .git（文件或目录，兼容 worktree/submodule）。
    pub(super) fn has_git(&self) -> bool {
        self.root.join(".git").exists()
    }
    /// 仓库根目录是否存在任意忽略文件。
    pub(super) fn has_root_ignore_file(&self) -> bool {
        [".gitignore", ".ignore", ".rgignore"]
            .into_iter()
            .any(|name| fs::metadata(self.root.join(name)).is_ok_and(|m| m.is_file()))
    }
    /// 传给 rg 的 --glob 排除项（仅用户显式 exclude_paths）。
    fn rg_exclusions(&self) -> Vec<String> {
        self.filters
            .iter()
            .map(|g| g.glob().glob().to_string())
            .collect()
    }
    pub fn with_limits(mut self, lines: usize, chars: usize) -> Self {
        self.lines = lines.clamp(1, 500);
        self.chars = chars.clamp(20, 10000);
        self
    }
    /// 词法规范化 + 真实路径边界校验（仅一次 canonicalize，不再用 cap_std 逐级开句柄）。
    fn resolve(&self, input: &str) -> Result<PathBuf, String> {
        let outside = || format!("path outside codebase: {input}");
        let s = input.trim().replace('\\', "/");
        if s.is_empty() {
            return Err("missing or invalid path".into());
        }
        let path = if s == "/codebase" {
            Path::new(".")
        } else if let Some(rest) = s.strip_prefix("/codebase/") {
            Path::new(rest)
        } else if Path::new(&s).is_absolute() {
            Path::new(&s)
                .strip_prefix(&self.root)
                .or_else(|_| Path::new(&s).strip_prefix(&self.canonical_root))
                .map_err(|_| outside())?
        } else {
            Path::new(&s)
        };
        let mut p = PathBuf::new();
        for part in path.components() {
            match part {
                Component::Normal(name) if !name.to_string_lossy().contains(':') => p.push(name),
                Component::CurDir => (),
                Component::ParentDir if p.pop() => (),
                _ => return Err(outside()),
            }
        }
        if p.as_os_str().is_empty() {
            p.push(".")
        }
        // Check symlink escape against canonical root for the path itself or its deepest existing ancestor.
        let mut probe = self.full(&p);
        loop {
            match fs::canonicalize(&probe) {
                Ok(real) => {
                    if !real.starts_with(&self.canonical_root) {
                        return Err(outside());
                    }
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Err(outside()),
                Err(_) => {
                    if probe == self.root || probe == self.canonical_root || !probe.pop() {
                        break;
                    }
                }
            }
        }
        if p.ancestors().any(|a| self.excluded(a)) {
            return Err("path excluded".into());
        }
        Ok(p)
    }
    fn trim(&self, text: &str) -> String {
        let mut iter = text.split('\n');
        let mut out = iter
            .by_ref()
            .take(self.lines)
            .map(|line| {
                String::from_utf16_lossy(&line.encode_utf16().take(self.chars).collect::<Vec<_>>())
            })
            .collect::<Vec<_>>()
            .join("\n");
        if iter.next().is_some() {
            out.push_str("\n... (lines truncated) ...")
        }
        out
    }
    pub async fn execute(&self, cmd: Value) -> String {
        let tools = self.clone();
        tokio::task::spawn_blocking(move || {
            tools.run(&cmd).unwrap_or_else(|e| format!("Error: {e}"))
        })
        .await
        .unwrap_or_else(|_| "Error: tool execution failed".into())
    }
    pub async fn batch(&self, args: &Value) -> String {
        self.batch_observed(args, |_, _| {}).await
    }
    pub async fn batch_observed(
        &self,
        args: &Value,
        mut observe: impl FnMut(&Value, &str),
    ) -> String {
        let Some(obj) = args.as_object() else {
            return "Error: missing or invalid tool args".into();
        };
        let mut jobs = Vec::new();
        for (key, cmd) in obj
            .iter()
            .filter(|(k, _)| k.starts_with("command"))
            .take(20)
        {
            let t = self.clone();
            let c = cmd.clone();
            jobs.push((key, tokio::spawn(async move { t.execute(c).await })));
        }
        let mut result = String::new();
        for (k, job) in jobs {
            let output = job
                .await
                .unwrap_or_else(|_| "Error: tool execution failed".into());
            observe(&obj[k], &output);
            result.push_str(&format!("<{k}_result>\n{output}\n</{k}_result>"));
        }
        result
    }
    fn run(&self, c: &Value) -> Result<String, String> {
        if !c.is_object() {
            return Err("missing or invalid command".into());
        }
        let mut kind = c["type"].as_str().unwrap_or_default();
        if kind.is_empty() {
            if c["file"].is_string() {
                kind = "readfile";
            } else if c["pattern"].is_string() && c["path"].is_string() {
                kind = "rg";
            }
        }
        let file = kind == "readfile";
        if !matches!(kind, "readfile" | "ls" | "tree" | "rg" | "glob") {
            return Err(format!("unknown command type '{kind}'"));
        }
        let pattern = c["pattern"].as_str().unwrap_or_default();
        if matches!(kind, "rg" | "glob") && pattern.is_empty() {
            return Err("missing or invalid pattern".into());
        }
        let raw = c[if file { "file" } else { "path" }]
            .as_str()
            .unwrap_or_default();
        if file && raw.is_empty() {
            return Err("missing or invalid file path".into());
        }
        let p = self.resolve(raw)?;
        let full = self.full(&p);
        let meta = fs::metadata(&full).ok();
        match kind {
            "readfile" => self.readfile(&p, c).map_err(|e| {
                if e.kind() == io::ErrorKind::NotFound || e.kind() == io::ErrorKind::InvalidInput {
                    format!("file not found: {raw}")
                } else {
                    format!("{e}: {raw}")
                }
            }),
            "rg" if meta.is_none() => Err(format!("path does not exist: {raw}")),
            "rg" => self.grep(&p, pattern, c),
            "glob" => self.glob(&p, pattern, c),
            _ if meta.is_none() => Err(format!("dir not found: {raw}")),
            _ if !meta.unwrap().is_dir() => Err(format!("not a directory: {raw}")),
            "ls" => self.ls(&p, c).map_err(|e| format!("{e}: {raw}")),
            _ => self
                .tree(&p, raw, c)
                .map_err(|e| format!("failed to generate tree for {raw}: {e}")),
        }
    }
    fn readfile(&self, p: &Path, c: &Value) -> io::Result<String> {
        let full = self.full(p);
        if !fs::metadata(&full)?.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut reader = BufReader::new(File::open(&full)?);
        let start = c["start_line"].as_u64().unwrap_or(1).max(1);
        let end = c["end_line"]
            .as_u64()
            .filter(|n| *n > 0)
            .unwrap_or(u64::MAX);
        let mut out = Vec::new();
        for n in 1..=end {
            let mut bytes = vec![];
            let mut chunk = (&mut reader).take((self.chars * 4 + 1) as u64);
            chunk.read_until(b'\n', &mut bytes)?;
            let more = if bytes.last() == Some(&b'\n') {
                bytes.pop();
                true
            } else if chunk.limit() == 0 {
                loop {
                    let buf = reader.fill_buf()?;
                    if buf.is_empty() {
                        break false;
                    }
                    if let Some(i) = buf.iter().position(|b| *b == b'\n') {
                        reader.consume(i + 1);
                        break true;
                    }
                    let n = buf.len();
                    reader.consume(n);
                }
            } else {
                false
            };
            if n >= start {
                out.push(format!("{n}:{}", String::from_utf8_lossy(&bytes)));
                if out.len() > self.lines {
                    break;
                }
            }
            if !more {
                break;
            }
        }
        Ok(self.trim(&out.join("\n")))
    }
}
