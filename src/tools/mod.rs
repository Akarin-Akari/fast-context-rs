mod listing;
mod search;
use cap_std::fs::Dir;
use serde_json::Value;
use std::{
    io::{self, BufRead, BufReader, Read},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

#[derive(Clone)]
pub struct Tools {
    root: PathBuf,
    dir: Arc<Dir>,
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
        let dir = Arc::new(Dir::open_ambient_dir(&root, cap_std::ambient_authority())?);
        Ok(Self {
            root,
            filters: Arc::default(),
            prune: std::env::var("FC_INCLUDE_GENERATED").as_deref() != Ok("1"),
            dir,
            lines: limit("FC_RESULT_MAX_LINES", 50, 1, 500),
            chars: limit("FC_LINE_MAX_CHARS", 250, 20, 10000),
        })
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
    fn excluded(&self, path: &Path) -> bool {
        let Some(name) = path.file_name() else {
            return false;
        };
        let rel = path.strip_prefix(".").unwrap_or(path);
        if self
            .filters
            .iter()
            .any(|g| g.is_match(name) || g.is_match(rel))
        {
            return true;
        }
        let n = name.to_string_lossy();
        self.prune
            && (matches!(
                &*n,
                "node_modules"
                    | "target"
                    | "dist"
                    | ".venv"
                    | "venv"
                    | "__pycache__"
                    | ".next"
                    | ".gradle"
            ) || n.starts_with(".venv-"))
            && self.dir.symlink_metadata(path).is_ok_and(|m| m.is_dir())
    }
    pub fn with_limits(mut self, lines: usize, chars: usize) -> Self {
        self.lines = lines.clamp(1, 500);
        self.chars = chars.clamp(20, 10000);
        self
    }
    // Only the trusted root is opened with ambient authority. All subsequent
    // filesystem operations are relative to the capability, including ignore files.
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
        if self
            .dir
            .metadata(&p)
            .is_err_and(|e| e.kind() == io::ErrorKind::PermissionDenied)
        {
            return Err(outside());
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
        let kind = c["type"].as_str().unwrap_or_default();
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
        let meta = self.dir.metadata(&p).ok();
        match kind {
            "readfile" => self
                .readfile(&p, c)
                .map_err(|_| format!("file not found: {raw}")),
            "rg" if meta.is_none() => Err(format!("path does not exist: {raw}")),
            "rg" => self.grep(&p, pattern, c),
            "glob" => Ok(self.glob(&p, pattern, c)),
            _ if meta.is_none() => Err(format!("dir not found: {raw}")),
            _ if !meta.unwrap().is_dir() => Err(format!("not a directory: {raw}")),
            "ls" => self.ls(&p, c).map_err(|_| format!("dir not found: {raw}")),
            _ => self
                .tree(&p, raw, c)
                .map_err(|_| format!("failed to generate tree for {raw}")),
        }
    }
    fn readfile(&self, p: &Path, c: &Value) -> io::Result<String> {
        if !self.dir.metadata(p)?.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut reader = BufReader::new(self.dir.open(p)?);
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
