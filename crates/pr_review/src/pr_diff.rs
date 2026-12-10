use anyhow::{Context as _, Result, bail};
use futures::future;
use futures_lite::AsyncWriteExt as _;
use std::path::Path;
use util::command::{Stdio, new_command};

use crate::github::GithubRepo;

const MAX_FILE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct PrFileDiff {
    pub path: String,
    pub old_path: Option<String>,
    pub old_text: Option<String>,
    pub new_text: Option<String>,
    pub is_binary: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PrDiff {
    pub merge_base: String,
    pub head: String,
    pub files: Vec<PrFileDiff>,
}

async fn run_git(work_dir: &Path, args: &[&str], stdin: Option<Vec<u8>>) -> Result<Vec<u8>> {
    let mut command = new_command("git");
    command
        .args(args)
        .current_dir(work_dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().context("failed to run git")?;
    let input = child.stdin.take();
    let write = async move {
        if let (Some(mut input), Some(bytes)) = (input, stdin) {
            input.write_all(&bytes).await?;
            input.flush().await?;
        }
        std::io::Result::Ok(())
    };
    let (write_result, output) = future::join(write, child.output()).await;
    let output = output.context("failed to wait for git")?;
    write_result.context("failed to write to git")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

/// Returns `(remote name, url)` for every remote of the repository.
pub async fn remote_urls(work_dir: &Path) -> Result<Vec<(String, String)>> {
    let output = run_git(
        work_dir,
        &["config", "--get-regexp", r"^remote\..*\.url$"],
        None,
    )
    .await
    .unwrap_or_default();
    Ok(parse_remote_urls(&String::from_utf8_lossy(&output)))
}

fn parse_remote_urls(output: &str) -> Vec<(String, String)> {
    output
        .lines()
        .filter_map(|line| {
            let (key, url) = line.split_once(' ')?;
            let name = key.strip_prefix("remote.")?.strip_suffix(".url")?;
            Some((name.to_string(), url.trim().to_string()))
        })
        .collect()
}

async fn has_commit(work_dir: &Path, oid: &str) -> bool {
    run_git(
        work_dir,
        &["cat-file", "-e", &format!("{oid}^{{commit}}")],
        None,
    )
    .await
    .is_ok()
}

pub(crate) async fn ensure_commits(
    work_dir: &Path,
    repo: &GithubRepo,
    number: u64,
    base_ref_name: &str,
    base_oid: &str,
    head_oid: &str,
) -> Result<()> {
    if has_commit(work_dir, head_oid).await && has_commit(work_dir, base_oid).await {
        return Ok(());
    }
    let head_ref = format!("refs/pull/{number}/head");
    let base_ref = format!("refs/heads/{base_ref_name}");
    run_git(
        work_dir,
        &[
            "fetch",
            "--no-tags",
            "--quiet",
            &repo.remote,
            &head_ref,
            &base_ref,
        ],
        None,
    )
    .await
    .with_context(|| {
        format!(
            "failed to fetch pull request #{number} from {}",
            repo.remote
        )
    })?;
    if !has_commit(work_dir, base_oid).await {
        run_git(
            work_dir,
            &["fetch", "--no-tags", "--quiet", &repo.remote, base_oid],
            None,
        )
        .await?;
    }
    if !has_commit(work_dir, head_oid).await {
        bail!("commit {head_oid} of pull request #{number} is not available after fetching");
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
struct NameStatus {
    status: char,
    old_path: Option<String>,
    path: String,
}

impl NameStatus {
    /// `git cat-file --batch` reads newline-separated requests, so a path containing a newline
    /// cannot be requested without shifting every later response.
    fn can_request_blobs(&self) -> bool {
        !self.path.contains('\n')
            && !self
                .old_path
                .as_deref()
                .is_some_and(|path| path.contains('\n'))
    }
}

const MISSING_OBJECT: &str = "0000000000000000000000000000000000000000";

fn parse_name_status(output: &[u8]) -> Result<Vec<NameStatus>> {
    let mut entries = Vec::new();
    let mut fields = output
        .split(|byte| *byte == 0)
        .map(|field| String::from_utf8_lossy(field).into_owned());
    while let Some(status) = fields.next() {
        let Some(kind) = status.chars().next() else {
            continue;
        };
        let first = fields.next().context("truncated git diff output")?;
        if kind == 'R' || kind == 'C' {
            let second = fields.next().context("truncated git diff output")?;
            entries.push(NameStatus {
                status: kind,
                old_path: Some(first),
                path: second,
            });
        } else {
            entries.push(NameStatus {
                status: kind,
                old_path: None,
                path: first,
            });
        }
    }
    Ok(entries)
}

/// Reads `git cat-file --batch` output for the given requests, in order.
/// Missing objects yield `None`.
fn parse_cat_file_batch(mut output: &[u8], count: usize) -> Result<Vec<Option<Vec<u8>>>> {
    let mut blobs = Vec::with_capacity(count);
    for _ in 0..count {
        let header_end = output
            .iter()
            .position(|byte| *byte == b'\n')
            .context("truncated git cat-file output")?;
        let header = std::str::from_utf8(&output[..header_end])?;
        output = &output[header_end + 1..];
        if header.ends_with(" missing") || header.ends_with(" ambiguous") {
            blobs.push(None);
            continue;
        }
        let size: usize = header
            .rsplit(' ')
            .next()
            .and_then(|size| size.parse().ok())
            .with_context(|| format!("unexpected git cat-file header {header:?}"))?;
        let content = output
            .get(..size)
            .context("truncated git cat-file content")?
            .to_vec();
        output = output.get(size + 1..).unwrap_or_default();
        blobs.push(Some(content));
    }
    Ok(blobs)
}

fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8000).any(|byte| *byte == 0)
}

pub async fn load_pr_diff(
    work_dir: &Path,
    repo: &GithubRepo,
    number: u64,
    base_ref_name: &str,
    base_oid: &str,
    head_oid: &str,
) -> Result<PrDiff> {
    ensure_commits(work_dir, repo, number, base_ref_name, base_oid, head_oid).await?;
    let merge_base =
        String::from_utf8(run_git(work_dir, &["merge-base", base_oid, head_oid], None).await?)?
            .trim()
            .to_string();
    let entries = parse_name_status(
        &run_git(
            work_dir,
            &[
                "diff",
                "--name-status",
                "-z",
                "-M",
                "--no-ext-diff",
                &merge_base,
                head_oid,
            ],
            None,
        )
        .await?,
    )?;

    let mut requests = String::new();
    for entry in &entries {
        if entry.can_request_blobs() {
            let old_path = entry.old_path.as_deref().unwrap_or(&entry.path);
            requests.push_str(&format!(
                "{merge_base}:{old_path}\n{head_oid}:{}\n",
                entry.path
            ));
        } else {
            requests.push_str(&format!("{MISSING_OBJECT}\n{MISSING_OBJECT}\n"));
        }
    }
    let blobs = if entries.is_empty() {
        Vec::new()
    } else {
        let output = run_git(
            work_dir,
            &["cat-file", "--batch"],
            Some(requests.into_bytes()),
        )
        .await?;
        parse_cat_file_batch(&output, entries.len() * 2)?
    };

    let mut blobs = blobs.into_iter();
    let mut files = Vec::with_capacity(entries.len());
    for entry in entries {
        let old_blob = blobs.next().flatten().filter(|_| entry.status != 'A');
        let new_blob = blobs.next().flatten().filter(|_| entry.status != 'D');
        let too_large = [&old_blob, &new_blob]
            .into_iter()
            .flatten()
            .any(|blob| blob.len() > MAX_FILE_BYTES);
        let binary = too_large
            || !entry.can_request_blobs()
            || [&old_blob, &new_blob]
                .into_iter()
                .flatten()
                .any(|blob| is_binary(blob));
        let to_text =
            |blob: Option<Vec<u8>>| blob.map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
        files.push(PrFileDiff {
            path: entry.path,
            old_path: entry.old_path,
            old_text: if binary { None } else { to_text(old_blob) },
            new_text: if binary { None } else { to_text(new_blob) },
            is_binary: binary,
        });
    }

    Ok(PrDiff {
        merge_base,
        head: head_oid.to_string(),
        files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_name_status() {
        let output = b"M\0src/a.rs\0R087\0old/b.rs\0new/b.rs\0A\0c.txt\0D\0d.txt\0";
        let entries = parse_name_status(output).unwrap();
        assert_eq!(
            entries,
            vec![
                NameStatus {
                    status: 'M',
                    old_path: None,
                    path: "src/a.rs".into()
                },
                NameStatus {
                    status: 'R',
                    old_path: Some("old/b.rs".into()),
                    path: "new/b.rs".into()
                },
                NameStatus {
                    status: 'A',
                    old_path: None,
                    path: "c.txt".into()
                },
                NameStatus {
                    status: 'D',
                    old_path: None,
                    path: "d.txt".into()
                },
            ]
        );
    }

    #[test]
    fn test_parse_remote_urls() {
        let output = "remote.origin.url https://github.com/me/fork.git\nremote.upstream.url git@github.com:org/repo.git\n";
        assert_eq!(
            parse_remote_urls(output),
            vec![
                (
                    "origin".to_string(),
                    "https://github.com/me/fork.git".to_string()
                ),
                (
                    "upstream".to_string(),
                    "git@github.com:org/repo.git".to_string()
                ),
            ]
        );
    }

    #[test]
    fn test_parse_cat_file_batch() {
        let output = b"aaaa blob 5\nhello\nbase:missing.txt missing\nbbbb blob 0\n\n";
        let blobs = parse_cat_file_batch(output, 3).unwrap();
        assert_eq!(blobs, vec![Some(b"hello".to_vec()), None, Some(Vec::new())]);
    }
}
