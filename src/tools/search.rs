use super::*;
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{BinaryDetection, SearcherBuilder, sinks::Bytes};
use ignore::{
    gitignore::{Gitignore, GitignoreBuilder},
    overrides::OverrideBuilder,
};
use std::{
    process::{Command, Stdio},
    sync::OnceLock,
    time::{Duration, Instant},
};

const RG_TIMEOUT: Duration = Duration::from_secs(30);
const RG_MAX_OUTPUT: u64 = 10 * 1024 * 1024;

fn str_list(v: &Value) -> impl Iterator<Item = &str> {
    v.as_array().into_iter().flatten().filter_map(Value::as_str)
}

/// 查找顺序：FC_RG_PATH → 与本程序同目录的 rg → PATH 中的 rg。结果进程内缓存。
fn rg_binary() -> Option<&'static Path> {
    static RG: OnceLock<Option<PathBuf>> = OnceLock::new();
    RG.get_or_init(|| {
        let exe = if cfg!(windows) { "rg.exe" } else { "rg" };
        let mut candidates = Vec::new();
        if let Some(p) = std::env::var_os("FC_RG_PATH").filter(|p| !p.is_empty()) {
            candidates.push(PathBuf::from(p));
        }
        if let Some(dir) = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(Path::to_owned))
        {
            candidates.push(dir.join(exe));
        }
        if let Some(paths) = std::env::var_os("PATH") {
            candidates.extend(std::env::split_paths(&paths).map(|d| d.join(exe)));
        }
        candidates.into_iter().find(|p| p.is_file())
    })
    .as_deref()
}

/// 运行子进程，限制 30 秒与 10 MiB 输出（与 Node execFile 参数一致），超时即 kill。
fn run_with_timeout(
    mut cmd: Command,
    timeout: Duration,
) -> Result<(Option<i32>, String, String), String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn rg: {e}"))?;
    let read = |r: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(r) = r {
                let _ = r.take(RG_MAX_OUTPUT).read_to_end(&mut buf);
            }
            String::from_utf8_lossy(&buf).into_owned()
        })
    };
    let out = read(child.stdout.take().map(|s| Box::new(s) as _));
    let err = read(child.stderr.take().map(|s| Box::new(s) as _));
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if start.elapsed() < timeout => std::thread::sleep(Duration::from_millis(5)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("rg timed out after {}s", timeout.as_secs()));
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    Ok((status.code(), stdout, stderr))
}

impl Tools {
    pub(super) fn rules(&self, base: &Path) -> Gitignore {
        let mut b = GitignoreBuilder::new(base.strip_prefix(".").unwrap_or(base));
        for name in [".gitignore", ".ignore", ".rgignore"] {
            let path = self.full(&base.join(name));
            if !fs::metadata(&path).is_ok_and(|m| m.is_file()) {
                continue;
            }
            if let Ok(file) = File::open(path) {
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
    /// 与 Node 原版一致：优先调用原生 ripgrep 子进程（多线程、原生路径遍历）。
    /// 找不到 rg 时才回退到进程内实现。设置 FC_RG_DISABLED=1 可强制回退。
    pub(super) fn grep(&self, p: &Path, pattern: &str, c: &Value) -> Result<String, String> {
        if std::env::var("FC_RG_DISABLED").as_deref() != Ok("1")
            && let Some(rg) = rg_binary()
        {
            return self.grep_rg(rg, p, pattern, c);
        }
        self.grep_native(p, pattern, c)
    }

    fn grep_rg(&self, rg: &Path, p: &Path, pattern: &str, c: &Value) -> Result<String, String> {
        let mut cmd = Command::new(rg);
        cmd.current_dir(&self.root)
            .env("RIPGREP_CONFIG_PATH", "")
            .args(["--no-heading", "-n", "--null"])
            .args(["--path-separator", "/", "--max-count", "50"]);
        if !self.prune {
            cmd.arg("--no-ignore");
        }
        if c["case_sensitive"] == false {
            cmd.arg("-i");
        }
        for g in str_list(&c["include"]) {
            cmd.arg("--glob").arg(g);
        }
        for g in str_list(&c["exclude"]) {
            cmd.arg("--glob").arg(format!("!{g}"));
        }
        for g in self.rg_exclusions() {
            cmd.arg("--glob").arg(format!("!{g}"));
        }
        cmd.arg("-e").arg(pattern).arg("--").arg(p);
        let (code, stdout, stderr) = run_with_timeout(cmd, RG_TIMEOUT)?;
        match code {
            Some(0) => {}
            Some(1) => return Ok("(no matches)".into()),
            _ if !stderr.trim().is_empty() => return Ok(self.trim(&self.remap(&stderr))),
            _ => return Err(format!("rg exited with {code:?}")),
        }
        let mut rows = Vec::new();
        for line in stdout.split('\n') {
            rows.push(match line.split_once('\0') {
                Some((file, rest)) => format!("{}:{rest}", virtual_name(Path::new(file))),
                None => line.to_string(),
            });
        }
        let out = self.remap(&rows.join("\n"));
        Ok(if out.trim().is_empty() {
            "(no matches)".into()
        } else {
            self.trim(&out)
        })
    }

    fn remap(&self, text: &str) -> String {
        text.replace(self.root.to_string_lossy().as_ref(), "/codebase")
    }

    fn grep_native(&self, p: &Path, pattern: &str, c: &Value) -> Result<String, String> {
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
        let apply_ignore = self.prune && self.has_git();
        let mut stack = vec![(p.to_owned(), 0)];
        let mut parents = p.ancestors().skip(1).collect::<Vec<_>>();
        if p == Path::new(".") {
            parents.clear()
        }
        let mut rules = if apply_ignore {
            parents
                .into_iter()
                .rev()
                .map(|d| self.rules(d))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let inherited = rules.len();
        let mut output = String::new();
        let mut count = 0;
        while let Some((path, depth)) = stack.pop() {
            if apply_ignore {
                rules.truncate(inherited + depth);
            }
            let full = self.full(&path);
            let Ok(m) = fs::symlink_metadata(&full) else {
                continue;
            };
            let dir = m.is_dir();
            if depth > 0 {
                let filter = filters.matched(&path, dir);
                if filter.is_ignore() {
                    continue;
                }
                if !filter.is_whitelist() {
                    let clean = path.strip_prefix(".").unwrap_or(&path);
                    let ignored = if apply_ignore {
                        rules
                            .iter()
                            .rev()
                            .map(|r: &Gitignore| r.matched(clean, dir))
                            .find(|v| !v.is_none())
                    } else {
                        None
                    };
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
                if apply_ignore {
                    rules.push(self.rules(&path));
                }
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
            let Ok(file) = File::open(&full) else {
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
