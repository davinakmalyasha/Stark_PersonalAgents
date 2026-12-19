//! VCS routes — ports of upstream `packages/core/src/plugin/vcs/git.ts`
//! (info/base/branches/status/diff against a git checkout) and
//! `packages/server/src/handlers/vcs.ts`. (MIT, OpenCode authors.)
//!
//! DIVERGES FROM vendor/opencode (packages/core/src/plugin/vcs/git.ts):
//! only the git provider exists (hg init shells out to `hg` when
//! present, other hg reads are unsupported); untracked-file stats and
//! patches use the per-file `--no-index` commands instead of the
//! throwaway-index batch prefetch (same outputs, more processes).

use super::*;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Instant;

const MAX_TOTAL_PATCH_BYTES: usize = 10_000_000;
const MAX_PATCH_BYTES: usize = 10_000_000;
const FULL_CONTEXT: usize = 1_000_000;

pub(crate) const GIT_CFG: &[&str] = &[
    "--no-optional-locks",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.longpaths=true",
    "-c",
    "core.quotepath=false",
];

struct RunOut {
    code: i32,
    text: String,
    truncated: bool,
}

fn run_git(args: &[&str], cwd: &Path, max_output: Option<usize>) -> RunOut {
    let result = std::process::Command::new(git_executable())
        .args(GIT_CFG)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output();
    match result {
        Ok(output) => {
            let truncated = max_output.is_some_and(|max| output.stdout.len() > max);
            let mut bytes = output.stdout;
            if let Some(max) = max_output {
                bytes.truncate(max);
            }
            RunOut {
                code: output.status.code().unwrap_or(-1),
                text: String::from_utf8_lossy(&bytes).to_string(),
                truncated,
            }
        }
        Err(_) => RunOut {
            code: 1,
            text: String::new(),
            truncated: false,
        },
    }
}

pub(crate) fn git_executable() -> String {
    std::env::var("GIT").unwrap_or_else(|_| "git".to_string())
}

fn git_lines(args: &[&str], cwd: &Path) -> Vec<String> {
    run_git(args, cwd, None)
        .text
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect()
}

fn git_text(args: &[&str], cwd: &Path) -> String {
    run_git(args, cwd, None).text
}

fn kind_of(code: &str) -> &'static str {
    if code == "??" {
        return "added";
    }
    if code.contains('U') {
        return "modified";
    }
    if code.contains('A') && !code.contains('D') {
        return "added";
    }
    if code.contains('D') && !code.contains('A') {
        return "deleted";
    }
    "modified"
}

fn nuls(text: &str) -> Vec<String> {
    text.split('\0')
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

fn count_value(value: &str) -> usize {
    if value == "-" {
        0
    } else {
        value.trim().parse::<f64>().map(|n| n as usize).unwrap_or(0)
    }
}

#[derive(Debug, Clone)]
struct Stat {
    file: String,
    additions: usize,
    deletions: usize,
}

fn numstat(text: &str) -> Vec<Stat> {
    nuls(text)
        .iter()
        .filter_map(|item| {
            let first = item.find('\t')?;
            let second = item[first + 1..].find('\t').map(|at| at + first + 1)?;
            let file = &item[second + 1..];
            if file.is_empty() {
                return None;
            }
            Some(Stat {
                file: file.to_string(),
                additions: count_value(&item[..first]),
                deletions: count_value(&item[first + 1..second]),
            })
        })
        .collect()
}

#[derive(Debug, Clone)]
struct Item {
    file: String,
    code: String,
    status: &'static str,
}

#[derive(Debug)]
pub struct VcsDiffError(pub String);

struct Ctx {
    directory: PathBuf,
    worktree: PathBuf,
}

impl Ctx {
    fn new(directory: PathBuf) -> Self {
        let worktree = run_git(&["rev-parse", "--show-toplevel"], &directory, None);
        let worktree = if worktree.code == 0 && !worktree.text.trim().is_empty() {
            PathBuf::from(worktree.text.trim())
        } else {
            directory.clone()
        };
        Self {
            directory,
            worktree,
        }
    }

    fn is_repo(&self) -> bool {
        run_git(&["rev-parse", "--show-toplevel"], &self.directory, None).code == 0
    }

    fn branch_current(&self) -> Option<String> {
        let result = run_git(
            &["symbolic-ref", "--quiet", "--short", "HEAD"],
            &self.directory,
            None,
        );
        if result.code != 0 {
            return None;
        }
        let name = result.text.trim().to_string();
        (!name.is_empty()).then_some(name)
    }

    fn primary_remote(&self) -> Option<String> {
        let list = git_lines(&["remote"], &self.directory);
        if list.iter().any(|r| r == "origin") {
            return Some("origin".to_string());
        }
        if list.len() == 1 {
            return list.into_iter().next();
        }
        if list.iter().any(|r| r == "upstream") {
            return Some("upstream".to_string());
        }
        list.into_iter().next()
    }

    fn configured_branch(&self, list: &[String]) -> Option<(String, String)> {
        let result = run_git(&["config", "init.defaultBranch"], &self.directory, None);
        let name = result.text.trim().to_string();
        if name.is_empty() || !list.iter().any(|b| b == &name) {
            return None;
        }
        Some((name.clone(), name))
    }

    fn default_branch(&self) -> Option<(String, String)> {
        if let Some(remote) = self.primary_remote() {
            let head = run_git(
                &["symbolic-ref", &format!("refs/remotes/{remote}/HEAD")],
                &self.directory,
                None,
            );
            if head.code == 0 {
                let refname = head
                    .text
                    .trim()
                    .strip_prefix("refs/remotes/")
                    .unwrap_or("")
                    .to_string();
                if let Some(name) = refname.strip_prefix(&format!("{remote}/"))
                    && !name.is_empty()
                {
                    return Some((name.to_string(), refname));
                }
            }
        }
        let list = git_lines(
            &["for-each-ref", "--format=%(refname:lstrip=2)", "refs/heads"],
            &self.directory,
        );
        if let Some(configured) = self.configured_branch(&list) {
            return Some(configured);
        }
        if list.iter().any(|b| b == "main") {
            return Some(("main".to_string(), "main".to_string()));
        }
        if list.iter().any(|b| b == "master") {
            return Some(("master".to_string(), "master".to_string()));
        }
        None
    }

    fn has_head(&self) -> bool {
        run_git(&["rev-parse", "--verify", "HEAD"], &self.directory, None).code == 0
    }

    fn resolve(&self, reference: &str) -> Option<String> {
        let result = run_git(
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{reference}^{{commit}}"),
            ],
            &self.directory,
            None,
        );
        if result.code != 0 {
            return None;
        }
        let text = result.text.trim().to_string();
        (!text.is_empty()).then_some(text)
    }

    fn is_ancestor(&self, commit: &str, reference: &str) -> bool {
        if commit.len() < 40 || commit.len() > 64 || !commit.chars().all(|c| c.is_ascii_hexdigit())
        {
            return false;
        }
        run_git(
            &["merge-base", "--is-ancestor", commit, reference],
            &self.directory,
            None,
        )
        .code
            == 0
    }

    fn named_ref(&self, input: &str) -> Option<(String, String)> {
        if input == "HEAD"
            || input.ends_with("/HEAD")
            || input
                .chars()
                .any(|c| matches!(c, '~' | '^' | ':' | '@' | '{' | '}') || c.is_whitespace())
        {
            return None;
        }
        let full = git_text(
            &[
                "rev-parse",
                "--symbolic-full-name",
                "--verify",
                "--end-of-options",
                input,
            ],
            &self.directory,
        );
        let full = full.trim().to_string();
        let valid = (full.starts_with("refs/heads/") || full.starts_with("refs/remotes/"))
            && full.len() > "refs/heads/".len()
            && !full.ends_with("/HEAD");
        if !valid || self.resolve(&full).is_none() {
            return None;
        }
        let name = full
            .strip_prefix("refs/heads/")
            .map(str::to_string)
            .or_else(|| {
                full.strip_prefix("refs/remotes/").map(|rest| {
                    rest.split_once('/')
                        .map(|(_, tail)| tail.to_string())
                        .unwrap_or_else(|| rest.to_string())
                })
            })?;
        Some((name, full))
    }

    fn merge_base(&self, base: &str) -> Option<String> {
        let reference = self.resolve(base)?;
        let result = run_git(&["merge-base", &reference, "HEAD"], &self.directory, None);
        if result.code != 0 {
            return None;
        }
        let text = result.text.trim().to_string();
        (!text.is_empty()).then_some(text)
    }

    fn info(&self) -> Value {
        let current = self.branch_current();
        let root = self.default_branch();
        let mut branch = json!({});
        if let Some(current) = current {
            branch["current"] = json!(current);
        }
        if let Some((name, _)) = root {
            branch["default"] = json!(name);
        }
        let mut info = json!({"branch": branch});
        if self.is_repo() {
            info["provider"] = json!("git");
        }
        info
    }

    fn branches(&self, search: Option<&str>, limit: usize) -> Vec<String> {
        let needle = search.map(|s| s.trim().to_ascii_lowercase());
        git_lines(
            &[
                "for-each-ref",
                "--sort=refname",
                "--sort=-committerdate",
                "--format=%(refname:lstrip=2)%00%(symref)",
                "refs/heads",
                "refs/remotes",
            ],
            &self.directory,
        )
        .into_iter()
        .filter_map(|line| {
            let sep = line.find('\0')?;
            let name = &line[..sep];
            if name.is_empty() || !line[sep + 1..].is_empty() {
                return None;
            }
            if let Some(needle) = &needle
                && !name.to_ascii_lowercase().contains(needle.as_str())
            {
                return None;
            }
            Some(name.to_string())
        })
        .take(limit)
        .collect()
    }

    fn base(&self) -> Result<Option<Value>, VcsDiffError> {
        if !self.has_head() {
            return Ok(None);
        }
        let Some(current) = self.branch_current() else {
            return Err(VcsDiffError("Choose a review base".to_string()));
        };
        let history: Vec<(String, String)> = git_lines(
            &[
                "reflog",
                "show",
                "--max-count=256",
                "--format=%H%x00%gs",
                &format!("refs/heads/{current}"),
            ],
            &self.directory,
        )
        .iter()
        .filter_map(|line| {
            let (commit, message) = line.split_once('\0')?;
            Some((commit.to_string(), message.to_string()))
        })
        .collect();
        let renamed = history
            .iter()
            .any(|(_, message)| message.starts_with("Branch: renamed "));
        let creation = if renamed {
            None
        } else {
            history
                .iter()
                .find(|(_, message)| message.starts_with("branch: Created from "))
        };
        if let Some((commit, message)) = creation
            && let Some(origin) = message.strip_prefix("branch: Created from ")
            && let Some(candidate) = self.named_ref(origin)
            && candidate.0 != current
            && self.is_ancestor(commit, "HEAD")
            && self.is_ancestor(commit, &candidate.1)
        {
            return Ok(Some(json!({
                "name": candidate.0,
                "ref": candidate.1,
                "source": "reflog",
            })));
        }
        let Some((root_name, root_ref)) = self.default_branch() else {
            return Err(VcsDiffError("Choose a review base".to_string()));
        };
        if current != root_name {
            return Err(VcsDiffError("Choose a review base".to_string()));
        }
        let Some(candidate) = self.named_ref(&root_ref) else {
            return Err(VcsDiffError(
                "The default review base is unavailable".to_string(),
            ));
        };
        Ok(Some(json!({
            "name": root_name,
            "ref": candidate.1,
            "source": "default",
        })))
    }

    fn status_names(&self, untracked: &str, names: Option<&[String]>) -> Vec<Item> {
        let mut args: Vec<String> = vec![
            "status".to_string(),
            "--porcelain=v1".to_string(),
            format!("--untracked-files={untracked}"),
            "--no-renames".to_string(),
            "-z".to_string(),
            "--".to_string(),
        ];
        match names {
            Some(names) => args.extend(names.iter().map(|n| format!(":(literal){n}"))),
            None => args.push(".".to_string()),
        }
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        nuls(&git_text(&arg_refs, &self.directory))
            .into_iter()
            .filter_map(|item| {
                let file = item[3..].to_string();
                if file.is_empty() {
                    return None;
                }
                let code = item[..2].to_string();
                Some(Item {
                    file,
                    status: kind_of(&code),
                    code,
                })
            })
            .collect()
    }

    fn status_items(&self, untracked: &str) -> (Vec<Item>, Option<String>) {
        if untracked != "folders" {
            return (self.status_names("all", None), None);
        }
        let list = self.status_names("normal", None);
        let prefix = path_relative(&self.worktree, &self.directory);
        let prefix = if prefix == "." { String::new() } else { prefix };
        let covered = !prefix.is_empty()
            && list.iter().any(|item| {
                item.code == "??"
                    && item.file.ends_with('/')
                    && format!("{prefix}/").starts_with(&item.file)
            });
        if !covered {
            return (list, None);
        }
        let Ok(read_dir) = std::fs::read_dir(&self.directory) else {
            return (list, None);
        };
        let mut names: Vec<String> = read_dir
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        let mut entries: Vec<Item> = Vec::new();
        let started = Instant::now();
        let mut checked = 0usize;
        while checked < names.len()
            && entries.len() < MAX_FOLDER_ENTRIES
            && checked < MAX_FOLDER_SCAN
            && started.elapsed() < MAX_FOLDER_SCAN_MS
        {
            let batch: Vec<String> =
                names[checked..(checked + MAX_FOLDER_ENTRIES).min(names.len())].to_vec();
            checked += batch.len();
            entries.extend(self.status_names("normal", Some(&batch)));
        }
        let more = (entries.len() > MAX_FOLDER_ENTRIES || checked < names.len())
            .then(|| format!("{prefix}/"));
        entries.truncate(MAX_FOLDER_ENTRIES);
        (entries, more)
    }

    fn diff_names(&self, reference: &str, target: Option<&str>) -> Result<Vec<Item>, VcsDiffError> {
        let mut args: Vec<&str> = vec![
            "diff",
            "--no-ext-diff",
            "--no-renames",
            "--name-status",
            "-z",
            reference,
        ];
        if let Some(target) = target {
            args.push(target);
        }
        args.extend(["--", "."]);
        let result = run_git(&args, &self.directory, None);
        if result.code != 0 {
            return Err(VcsDiffError("Unable to list Git changes".to_string()));
        }
        let list = nuls(&result.text);
        let mut items = Vec::new();
        for (index, code) in list.iter().enumerate() {
            if index % 2 != 0 {
                continue;
            }
            let Some(file) = list.get(index + 1) else {
                continue;
            };
            if code.is_empty() || file.is_empty() {
                continue;
            }
            items.push(Item {
                file: file.clone(),
                status: kind_of(code),
                code: code.clone(),
            });
        }
        Ok(items)
    }

    fn stats(&self, reference: &str, target: Option<&str>) -> Vec<Stat> {
        let mut args: Vec<&str> = vec![
            "diff",
            "--no-ext-diff",
            "--no-renames",
            "--numstat",
            "-z",
            reference,
        ];
        if let Some(target) = target {
            args.push(target);
        }
        args.extend(["--", "."]);
        numstat(&run_git(&args, &self.directory, None).text)
    }

    fn diff_patch_text(
        &self,
        args: &[&str],
        cwd: &Path,
        context: Option<usize>,
        max_output: Option<usize>,
        drop_truncated: bool,
    ) -> (String, bool) {
        let mut full: Vec<String> = vec![
            "diff".to_string(),
            "--patch".to_string(),
            "--no-ext-diff".to_string(),
            "--no-renames".to_string(),
            format!("--unified={}", context.unwrap_or(3)),
        ];
        full.extend(args.iter().map(|a| a.to_string()));
        let refs: Vec<&str> = full.iter().map(String::as_str).collect();
        let result = run_git(&refs, cwd, max_output);
        let text = if drop_truncated && result.truncated {
            String::new()
        } else {
            result.text
        };
        (text, result.truncated)
    }

    fn patch_for_file(
        &self,
        reference: Option<&str>,
        item: &Item,
        target: Option<&str>,
        context: usize,
    ) -> String {
        if item.file.ends_with('/') && (item.code == "??" || reference.is_none()) {
            return String::new();
        }
        if item.code == "??" || reference.is_none() {
            let mut args: Vec<&str> = vec!["--no-index", "--", "/dev/null", &item.file];
            let (text, truncated) = self.diff_patch_text_no_index(&mut args, context);
            if !truncated && !text.is_empty() {
                return text;
            }
            return empty_patch(&item.file);
        }
        let reference = reference.expect("reference present for tracked patch");
        let mut args: Vec<String> = vec![reference.to_string()];
        if let Some(target) = target {
            args.push(target.to_string());
        }
        args.push("--".to_string());
        args.push(item.file.clone());
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let (text, truncated) = self.diff_patch_text(
            &arg_refs,
            &self.worktree,
            Some(context),
            Some(MAX_PATCH_BYTES),
            true,
        );
        if !truncated && !text.is_empty() {
            text
        } else {
            empty_patch(&item.file)
        }
    }

    fn diff_patch_text_no_index(&self, args: &mut Vec<&str>, context: usize) -> (String, bool) {
        let mut full: Vec<String> = vec![
            "diff".to_string(),
            "--patch".to_string(),
            "--no-index".to_string(),
            "--no-ext-diff".to_string(),
            "--no-renames".to_string(),
            format!("--unified={context}"),
        ];
        full.extend(args.drain(..).map(|a| a.to_string()));
        let refs: Vec<&str> = full.iter().map(String::as_str).collect();
        let result = run_git(&refs, &self.worktree, Some(MAX_PATCH_BYTES));
        let text = if result.truncated {
            String::new()
        } else {
            result.text
        };
        (text, result.truncated)
    }

    fn stat_untracked(&self, file: &str) -> Option<Stat> {
        if file.ends_with('/') {
            return None;
        }
        let result = run_git(
            &["diff", "--no-index", "--numstat", "--", "/dev/null", file],
            &self.worktree,
            Some(4096),
        );
        if result.truncated {
            return None;
        }
        let parts: Vec<&str> = result.text.split('\t').collect();
        if parts.len() < 2 {
            return None;
        }
        Some(Stat {
            file: file.to_string(),
            additions: count_value(parts[0]),
            deletions: count_value(parts[1]),
        })
    }

    fn status(&self) -> Vec<Value> {
        let (list, _more) = self.status_items("files");
        let stats: HashMap<String, (usize, usize)> = if self.has_head() {
            self.stats("HEAD", None)
                .into_iter()
                .map(|stat| (stat.file, (stat.additions, stat.deletions)))
                .collect()
        } else {
            HashMap::new()
        };
        let mut sorted = list;
        sorted.sort_by(|a, b| a.file.cmp(&b.file));
        sorted
            .into_iter()
            .map(|item| {
                let (additions, deletions) = stats
                    .get(&item.file)
                    .copied()
                    .or_else(|| {
                        (item.status == "added")
                            .then(|| self.stat_untracked(&item.file))
                            .flatten()
                            .map(|stat| (stat.additions, stat.deletions))
                    })
                    .unwrap_or((0, 0));
                json!({
                    "file": item.file,
                    "additions": additions,
                    "deletions": deletions,
                    "status": item.status,
                })
            })
            .collect()
    }

    fn files_assembly(
        &self,
        reference: Option<&str>,
        list: Vec<Item>,
        stat_map: &HashMap<String, (usize, usize)>,
        target: Option<&str>,
        context: usize,
    ) -> Vec<Value> {
        // One batch patch for tracked items (upstream patchAll), with
        // per-file fallbacks when the batch is capped or misses.
        let batch: HashMap<String, String> = match reference {
            Some(reference) => {
                let mut args: Vec<String> = vec![reference.to_string()];
                if let Some(target) = target {
                    args.push(target.to_string());
                }
                args.push("--".to_string());
                args.push(".".to_string());
                let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
                let (text, truncated) = self.diff_patch_text(
                    &arg_refs,
                    &self.directory,
                    Some(context),
                    Some(MAX_TOTAL_PATCH_BYTES),
                    false,
                );
                chunks_by_file(&text, truncated, &list)
            }
            None => HashMap::new(),
        };
        let batch_capped =
            reference.is_some() && batch.is_empty() && list.iter().any(|item| item.code != "??");
        let mut sorted = list;
        sorted.sort_by(|a, b| a.file.cmp(&b.file));
        let mut out: Vec<Value> = Vec::new();
        let mut total = 0usize;
        let mut capped = false;
        for item in &sorted {
            let (additions, deletions) = stat_map
                .get(&item.file)
                .copied()
                .or_else(|| {
                    (target.is_none() && item.status == "added")
                        .then(|| self.stat_untracked(&item.file))
                        .flatten()
                        .map(|stat| (stat.additions, stat.deletions))
                })
                .unwrap_or((0, 0));
            let patch = if capped {
                empty_patch(&item.file)
            } else if let Some(patch) = batch.get(&item.file) {
                patch.clone()
            } else if item.code != "??" && batch_capped {
                empty_patch(&item.file)
            } else {
                self.patch_for_file(reference, item, target, context)
            };
            let (patch, now_capped) = if capped {
                (patch, true)
            } else if total + patch.len() > MAX_TOTAL_PATCH_BYTES {
                (empty_patch(&item.file), true)
            } else {
                (patch, false)
            };
            capped = capped || now_capped;
            if !capped {
                total += patch.len();
                capped = total >= MAX_TOTAL_PATCH_BYTES;
            }
            out.push(json!({
                "file": item.file,
                "patch": patch,
                "additions": additions,
                "deletions": deletions,
                "status": item.status,
            }));
        }
        out
    }

    fn diff_against_ref(
        &self,
        reference: &str,
        target: Option<&str>,
        context: usize,
        untracked: &str,
    ) -> Result<Vec<Value>, VcsDiffError> {
        let list = self.diff_names(reference, target)?;
        let stats = self.stats(reference, target);
        let stat_map: HashMap<String, (usize, usize)> = stats
            .into_iter()
            .map(|stat| (stat.file, (stat.additions, stat.deletions)))
            .collect();
        let mut merged: Vec<Item> = list.clone();
        let mut more: Option<String> = None;
        if target.is_none() {
            let (extra, extra_more) = self.status_items(untracked);
            more = extra_more;
            for item in extra.into_iter().filter(|item| item.code == "??") {
                if !merged.iter().any(|existing| existing.file == item.file) {
                    merged.push(item);
                }
            }
        }
        let mut rows = self.files_assembly(Some(reference), merged, &stat_map, target, context);
        if let Some(folder) = more {
            rows.push(json!({
                "file": folder,
                "patch": "",
                "additions": 0,
                "deletions": 0,
                "status": "added",
                "more": true,
            }));
        }
        Ok(rows)
    }

    fn track(
        &self,
        reference: Option<&str>,
        context: usize,
        untracked: &str,
    ) -> Result<Vec<Value>, VcsDiffError> {
        match reference {
            None => {
                let (list, more) = self.status_items(untracked);
                let mut rows = self.files_assembly(None, list, &HashMap::new(), None, context);
                if let Some(folder) = more {
                    rows.push(json!({
                        "file": folder,
                        "patch": "",
                        "additions": 0,
                        "deletions": 0,
                        "status": "added",
                        "more": true,
                    }));
                }
                Ok(rows)
            }
            Some(reference) => self.diff_against_ref(reference, None, context, untracked),
        }
    }

    fn diff(
        &self,
        mode: &str,
        base: Option<&str>,
        context: usize,
        untracked: &str,
    ) -> Result<Vec<Value>, VcsDiffError> {
        if mode == "working" {
            let reference = self.has_head().then_some("HEAD");
            return self.track(reference, context, untracked);
        }
        if !self.has_head() {
            return if mode == "committed" {
                Ok(Vec::new())
            } else {
                self.track(None, context, untracked)
            };
        }
        let base_owned;
        let base_ref: Option<&str> = match base {
            Some(base) => Some(base),
            None => {
                base_owned = self.default_branch().map(|(_, reference)| reference);
                base_owned.as_deref()
            }
        };
        let reference = base_ref.and_then(|base| self.merge_base(base));
        let Some(reference) = reference else {
            return Err(VcsDiffError(match base_ref {
                Some(base) => format!("No merge base available for {base}"),
                None => "No review base available".to_string(),
            }));
        };
        let target = (mode == "committed").then_some("HEAD");
        self.diff_against_ref(&reference, target, context, untracked)
    }
}

const MAX_FOLDER_ENTRIES: usize = 500;
const MAX_FOLDER_SCAN: usize = 5_000;
const MAX_FOLDER_SCAN_MS: std::time::Duration = std::time::Duration::from_millis(1_000);

pub fn empty_patch(file: &str) -> String {
    // jsdiff formatPatch(structuredPatch(file, file, "", "", "", "", {context: 0}))
    format!("--- {file}\n+++ {file}\n@@ -0,0 +0,0 @@\n")
}

fn parse_quoted_path(value: &str) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut chars = value.char_indices().peekable();
    // value starts at the opening quote, already consumed by callers
    // that slice from it; here we parse from the opening quote.
    chars.next();
    while let Some((index, c)) = chars.next() {
        match c {
            '"' => return Some((out, index + 1)),
            '\\' => {
                let (_, next) = chars.next()?;
                match next {
                    't' => out.push('\t'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    other => out.push(other),
                }
            }
            other => out.push(other),
        }
    }
    None
}

fn parse_path_token(value: &str) -> String {
    if !value.starts_with('"') {
        return value.split('\t').next().unwrap_or(value).to_string();
    }
    parse_quoted_path(value)
        .map(|(parsed, _)| parsed)
        .unwrap_or_else(|| value.to_string())
}

fn file_from_diff_path(value: &str) -> Option<String> {
    if value.is_empty() || value == "/dev/null" {
        return None;
    }
    let file = parse_path_token(value);
    let file = file
        .strip_prefix("a/")
        .or_else(|| file.strip_prefix("b/"))
        .unwrap_or(&file)
        .to_string();
    (!file.is_empty()).then_some(file)
}

fn file_from_patch_chunk(chunk: &str) -> Option<String> {
    let next = chunk.lines().find_map(|line| line.strip_prefix("+++ "));
    let before = chunk.lines().find_map(|line| line.strip_prefix("--- "));
    if let Some(file) = next.and_then(file_from_diff_path) {
        return Some(file);
    }
    if let Some(file) = before.and_then(file_from_diff_path) {
        return Some(file);
    }
    let header = chunk
        .lines()
        .find_map(|line| line.strip_prefix("diff --git "))?;
    if let Some(rest) = header.strip_prefix('"') {
        let quoted = format!("\"{rest}");
        let (first, end) = parse_quoted_path(&quoted)?;
        let _ = (first, end);
        return None;
    }
    let separator = header.find(" b/")?;
    file_from_diff_path(&header[separator + 1..])
}

fn split_git_patch(text: &str, truncated: bool) -> Vec<String> {
    let mut starts: Vec<usize> = Vec::new();
    let mut search_from = 0;
    while let Some(at) = text[search_from..].find("diff --git ") {
        let absolute = search_from + at;
        if absolute == 0 || text.as_bytes()[absolute - 1] == b'\n' {
            starts.push(absolute);
        }
        search_from = absolute + 1;
    }
    let mut chunks: Vec<String> = starts
        .iter()
        .enumerate()
        .map(|(index, start)| {
            let end = starts.get(index + 1).copied().unwrap_or(text.len());
            text[*start..end].to_string()
        })
        .collect();
    if truncated {
        chunks.pop();
    }
    chunks
}

fn chunks_by_file(text: &str, truncated: bool, list: &[Item]) -> HashMap<String, String> {
    let mut map: HashMap<String, String> = HashMap::new();
    for (index, chunk) in split_git_patch(text, truncated).into_iter().enumerate() {
        let Some(file) =
            file_from_patch_chunk(&chunk).or_else(|| list.get(index).map(|item| item.file.clone()))
        else {
            continue;
        };
        map.entry(file).or_default().push_str(&chunk);
    }
    map
}

fn path_relative(root: &Path, target: &Path) -> String {
    use std::path::Component;
    let root_parts: Vec<String> = root
        .components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().to_string()),
            _ => None,
        })
        .collect();
    let target_parts: Vec<String> = target
        .components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().to_string()),
            _ => None,
        })
        .collect();
    let mut common = 0;
    while common < root_parts.len()
        && common < target_parts.len()
        && root_parts[common] == target_parts[common]
    {
        common += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in common..root_parts.len() {
        parts.push("..".to_string());
    }
    parts.extend(target_parts[common..].iter().cloned());
    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn diff_error_response(error: VcsDiffError) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"_tag": "ServiceUnavailableError", "service": "vcs", "message": error.0})),
    )
        .into_response()
}

fn ctx_for(state: &ServerState, query: &std::collections::HashMap<String, String>) -> Ctx {
    Ctx::new(PathBuf::from(crate::aliases::query_directory(state, query)))
}

/// `GET /api/vcs` (upstream `vcs.get`).
pub(crate) async fn vcs_info_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let ctx = ctx_for(&state, &query);
    crate::aliases::location_json(&state, &query, ctx.info())
}

/// `GET /api/vcs/base` (upstream `vcs.base`).
pub(crate) async fn vcs_base_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let ctx = ctx_for(&state, &query);
    match ctx.base() {
        Ok(base) => crate::aliases::location_json(&state, &query, base.unwrap_or(Value::Null)),
        Err(error) => diff_error_response(error),
    }
}

/// `GET /api/vcs/branch` (upstream `vcs.branch.list`).
pub(crate) async fn vcs_branches_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let ctx = ctx_for(&state, &query);
    let limit: usize = query
        .get("limit")
        .and_then(|raw| raw.parse().ok())
        .map(|limit: usize| limit.min(100))
        .unwrap_or(50);
    let branches = ctx.branches(query.get("search").map(String::as_str), limit);
    crate::aliases::location_json(&state, &query, json!(branches))
}

/// `GET /api/vcs/status` (upstream `vcs.status`).
pub(crate) async fn vcs_status_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let ctx = ctx_for(&state, &query);
    crate::aliases::location_json(&state, &query, Value::Array(ctx.status()))
}

/// `GET /api/vcs/diff` (upstream `vcs.diff`).
pub(crate) async fn vcs_diff_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let ctx = ctx_for(&state, &query);
    let mode = query.get("mode").map(String::as_str).unwrap_or("");
    if !matches!(mode, "working" | "branch" | "committed") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"_tag": "InvalidRequestError", "message": format!("invalid mode: {mode}"), "field": "mode"})),
        )
            .into_response();
    }
    let untracked = query
        .get("untracked")
        .map(String::as_str)
        .unwrap_or("files");
    if !matches!(untracked, "files" | "folders") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"_tag": "InvalidRequestError", "message": format!("invalid untracked: {untracked}"), "field": "untracked"})),
        )
            .into_response();
    }
    let context = match query.get("context") {
        Some(raw) => match raw.parse::<usize>() {
            Ok(parsed) => parsed,
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"_tag": "InvalidRequestError", "message": format!("invalid context: {raw}"), "field": "context"})),
                )
                    .into_response();
            }
        },
        None => FULL_CONTEXT,
    };
    match ctx.diff(
        mode,
        query.get("base").map(String::as_str),
        context,
        untracked,
    ) {
        Ok(rows) => crate::aliases::location_json(&state, &query, Value::Array(rows)),
        Err(error) => diff_error_response(error),
    }
}

fn find_vcs_root(directory: &Path) -> Option<PathBuf> {
    let mut current: Option<&Path> = Some(directory);
    while let Some(dir) = current {
        if dir.join(".git").exists() || dir.join(".hg").exists() {
            return Some(dir.to_path_buf());
        }
        current = dir.parent();
    }
    None
}

/// `POST /api/vcs/init` (upstream `vcs.init`): git/hg init in a
/// markerless project directory.
pub(crate) async fn vcs_init_handler(
    State(state): State<ServerState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let directory = PathBuf::from(crate::aliases::query_directory(&state, &query));
    let provider = query
        .get("provider")
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "git".to_string());
    if !directory.is_dir() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"_tag": "InvalidRequestError", "message": "Project directory does not exist", "field": "location"})),
        )
            .into_response();
    }
    let project_dir = find_vcs_root(&directory).unwrap_or_else(|| directory.clone());
    if find_vcs_root(&directory).is_some() {
        return (
            StatusCode::CONFLICT,
            Json(json!({"_tag": "ConflictError", "message": "Project already has version control", "resource": project_dir.to_string_lossy()})),
        )
            .into_response();
    }
    if provider != "git" && provider != "hg" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"_tag": "InvalidRequestError", "message": "Unknown VCS provider", "field": "provider"})),
        )
            .into_response();
    }
    let program = if provider == "hg" { "hg" } else { "git" };
    let initialized = std::process::Command::new(program)
        .arg("init")
        .current_dir(&project_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !initialized {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"_tag": "ServiceUnavailableError", "service": provider, "message": "VCS initialization failed"})),
        )
            .into_response();
    }
    state.config.reload();
    if let Ok(mut cache) = state.registry_cache.lock() {
        *cache = None;
    }
    state.event_feed.publish(&ServerEvent::new(
        "worktree.updated",
        json!({"projectID": stark_store::canonical_workspace_id(&project_dir.to_string_lossy())}),
    ));
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(args: &[&str], cwd: &Path) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("git available");
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn git_adapter_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(&["init", "-b", "main"], root);
        std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();
        git(&["add", "."], root);
        git(&["commit", "-m", "init"], root);
        std::fs::write(root.join("a.txt"), "one\nTWO\n").unwrap();
        std::fs::write(root.join("b.txt"), "new\n").unwrap();

        let ctx = Ctx::new(root.to_path_buf());
        let info = ctx.info();
        assert_eq!(info["provider"], "git");
        assert_eq!(info["branch"]["current"], "main");
        assert_eq!(info["branch"]["default"], "main");

        let branches = ctx.branches(None, 50);
        assert!(branches.iter().any(|b| b == "main"), "{branches:?}");

        let status = ctx.status();
        let a = status
            .iter()
            .find(|row| row["file"] == "a.txt")
            .expect("a row");
        assert_eq!(a["status"], "modified");
        assert_eq!(a["additions"], 1);
        let b = status
            .iter()
            .find(|row| row["file"] == "b.txt")
            .expect("b row");
        assert_eq!(b["status"], "added");
        assert_eq!(b["additions"], 1);

        let base = ctx.base().expect("base resolves").expect("base present");
        assert_eq!(base["name"], "main");
        assert_eq!(base["source"], "default");

        let diff = ctx.diff("working", None, 3, "files").expect("diff");
        let a_diff = diff
            .iter()
            .find(|row| row["file"] == "a.txt")
            .expect("a diff");
        assert!(
            a_diff["patch"].as_str().unwrap().contains("+TWO"),
            "{}",
            a_diff["patch"]
        );
        let b_diff = diff
            .iter()
            .find(|row| row["file"] == "b.txt")
            .expect("b diff");
        assert_eq!(b_diff["status"], "added");
        assert!(b_diff["patch"].as_str().unwrap().contains("+new"));

        let committed = ctx
            .diff("committed", None, 3, "files")
            .expect("committed diff");
        assert!(committed.is_empty(), "{committed:?}");
    }

    #[test]
    fn kind_and_numstat_parsing() {
        assert_eq!(kind_of("??"), "added");
        assert_eq!(kind_of("UU"), "modified");
        assert_eq!(kind_of("A "), "added");
        assert_eq!(kind_of(" D"), "deleted");
        assert_eq!(kind_of("AM"), "added");
        let stats = numstat("3\t1\ta.txt\0-\t-\tbin.dat\0");
        assert_eq!(stats.len(), 2);
        assert_eq!((stats[0].additions, stats[0].deletions), (3, 1));
        assert_eq!((stats[1].additions, stats[1].deletions), (0, 0));
        assert_eq!(
            empty_patch("x.txt"),
            "--- x.txt\n+++ x.txt\n@@ -0,0 +0,0 @@\n"
        );
    }
}
