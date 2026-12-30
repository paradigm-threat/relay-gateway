//! Candidate validation for the catalog's media-source-v1 template.
//! Callers must serialize validation and publication using the same prospective refs.
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};

pub const TEMPLATE: &str = "media-source-v1";
pub const MAX_BYTES: u64 = 50 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub struct Usage {
    pub objects: u64,
    pub bytes: u64,
}

fn git(path: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(path)
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1");
    command
}

pub fn published_roots(path: &Path) -> anyhow::Result<Vec<String>> {
    let result = git(path)
        .args([
            "for-each-ref",
            "--format=%(objectname)",
            "refs/heads",
            "refs/tags",
        ])
        .output()?;
    anyhow::ensure!(
        result.status.success(),
        "could not enumerate published refs"
    );
    Ok(String::from_utf8(result.stdout)?
        .lines()
        .map(str::to_owned)
        .collect())
}

struct Process(Child);

impl Process {
    fn success(&mut self) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.0.wait()?.success(),
            "Git could not validate the candidate history"
        );
        Ok(())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// Validate a complete candidate snapshot, including objects reachable through tags.
pub fn validate(path: &Path, roots: &[String]) -> anyhow::Result<Usage> {
    let shallow = git(path)
        .args(["rev-parse", "--is-shallow-repository"])
        .output()?;
    anyhow::ensure!(
        shallow.status.success() && shallow.stdout == b"false\n",
        "media-source admission requires complete history"
    );
    anyhow::ensure!(
        roots
            .iter()
            .all(|oid| oid.len() == 40 && oid.bytes().all(|b| b.is_ascii_hexdigit())),
        "expected complete SHA-1 object IDs"
    );
    if roots.is_empty() {
        return Ok(Usage {
            objects: 0,
            bytes: 0,
        });
    }
    let mut walk = Process(
        git(path)
            .args(["rev-list", "--objects", "--no-object-names", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let mut sizes = Process(
        git(path)
            .args([
                "cat-file",
                "--batch-check=%(objectname) %(objecttype) %(objectsize)",
            ])
            .stdin(Stdio::from(walk.0.stdout.take().unwrap()))
            .stdout(Stdio::piped())
            .spawn()?,
    );

    let input = walk.0.stdin.take().unwrap();
    let written = std::thread::scope(|scope| {
        let writer = scope.spawn(move || -> std::io::Result<()> {
            let mut input = input;
            for root in roots {
                writeln!(input, "{root}")?;
            }
            Ok(())
        });
        let result = collect_sizes(BufReader::new(sizes.0.stdout.take().unwrap()));
        if result.is_err() {
            let _ = walk.0.kill();
            let _ = sizes.0.kill();
        }
        let written = writer.join();
        result.and_then(|value| {
            written.map_err(|_| anyhow::anyhow!("Git input writer stopped"))??;
            Ok(value)
        })
    })?;
    walk.success()?;
    sizes.success()?;
    verify_blobs(path, written.1)?;
    Ok(written.0)
}

fn collect_sizes(reader: impl BufRead) -> anyhow::Result<(Usage, Vec<(String, usize)>)> {
    let mut usage = Usage {
        objects: 0,
        bytes: 0,
    };
    let mut blobs = Vec::new();
    for line in reader.lines() {
        let line = line?;
        let mut fields = line.split_ascii_whitespace();
        let oid = fields.next().unwrap_or("");
        let kind = fields.next().unwrap_or("");
        let size: u64 = fields.next().unwrap_or("").parse()?;
        anyhow::ensure!(
            !oid.is_empty() && matches!(kind, "blob" | "tree" | "commit" | "tag"),
            "missing or unrecognized candidate object"
        );
        usage.bytes = usage
            .bytes
            .checked_add(size)
            .ok_or_else(|| anyhow::anyhow!("size overflow"))?;
        anyhow::ensure!(
            usage.bytes <= MAX_BYTES,
            "media-source history exceeds the 50 MiB ceiling"
        );
        usage.objects += 1;
        if kind == "blob" {
            blobs.push((oid.to_owned(), size as usize));
        }
    }
    Ok((usage, blobs))
}

fn verify_blobs(path: &Path, blobs: Vec<(String, usize)>) -> anyhow::Result<()> {
    let mut child = Process(
        git(path)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let mut input = child.0.stdin.take().unwrap();
    let mut output = BufReader::new(child.0.stdout.take().unwrap());
    let mut header = String::new();
    let mut body = Vec::new();
    for (oid, size) in blobs {
        writeln!(input, "{oid}")?;
        input.flush()?;
        header.clear();
        output.read_line(&mut header)?;
        anyhow::ensure!(
            header.trim_end() == format!("{oid} blob {size}"),
            "candidate blob is unavailable"
        );
        body.resize(size + 1, 0);
        output.read_exact(&mut body)?;
        anyhow::ensure!(body[size] == b'\n', "invalid Git blob response");
        let text = std::str::from_utf8(&body[..size])
            .map_err(|_| anyhow::anyhow!("binary blob {oid} is not allowed by {TEMPLATE}"))?;
        anyhow::ensure!(
            !text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\t' | '\r' | '\n')),
            "binary blob {oid} is not allowed by {TEMPLATE}"
        );
    }
    drop(input);
    child.success()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_ceiling_counts_all_object_types() {
        let input = format!("a blob {}\nb tree 1\n", MAX_BYTES);
        assert!(collect_sizes(input.as_bytes())
            .unwrap_err()
            .to_string()
            .contains("50 MiB"));
        let exact = format!("a commit 1\nb blob {}\n", MAX_BYTES - 1);
        assert_eq!(collect_sizes(exact.as_bytes()).unwrap().0.bytes, MAX_BYTES);
    }

    #[test]
    fn admits_shared_text_history_and_rejects_binary_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let run = |args: &[&str]| {
            let output = git(path).args(args).output().unwrap();
            assert!(output.status.success(), "{:?}", output);
        };
        run(&["init", "-b", "main"]);
        run(&["config", "user.email", "test@example.invalid"]);
        run(&["config", "user.name", "Fixture"]);
        run(&["config", "commit.gpgsign", "false"]);
        std::fs::write(path.join("sample.json"), b"{\"title\":\"fixture\"}\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "source"]);
        let one = validate(path, &published_roots(path).unwrap()).unwrap();
        run(&["branch", "duplicate"]);
        assert_eq!(
            one,
            validate(path, &published_roots(path).unwrap()).unwrap()
        );
        std::fs::write(path.join("sample.json"), b"\x00\xff").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "binary"]);
        run(&["revert", "HEAD", "--no-edit"]);
        let error = validate(path, &published_roots(path).unwrap()).unwrap_err();
        assert!(error.to_string().contains("binary blob"));
        run(&[
            "-c",
            "tag.gpgsign=false",
            "tag",
            "-a",
            "archive",
            "-m",
            "Fixture",
            "HEAD~1",
        ]);
        run(&["reset", "--hard", "duplicate"]);
        assert!(validate(path, &published_roots(path).unwrap())
            .unwrap_err()
            .to_string()
            .contains("binary blob"));
        run(&["tag", "-d", "archive"]);
        assert_eq!(
            one,
            validate(path, &published_roots(path).unwrap()).unwrap()
        );
    }
}
