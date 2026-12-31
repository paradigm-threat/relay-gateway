//! Operator-only export and local Git signing for the Music ratings queue.
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use git2::{Index, IndexEntry, IndexTime, Oid, Repository};
use relay_server::catalog_policy::{self, CatalogRepoRecord};
use relay_server::handlers::mcp_taste::GitStore;
use relay_server::taste::{self, TasteStore};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const TASTE_REPO: &str = "clevos-music-taste";
const MAX_ROWS: usize = 100;

#[derive(Parser)]
#[command(about = "Review Relay ratings and sign a local candidate without publishing it")]
struct Args {
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Emit an operator-only snapshot over an authenticated connection.
    Export { queue: PathBuf },
    /// Print a candidate diff and an approval digest for the exact base and tree.
    Review {
        repo: PathBuf,
        base: String,
        snapshot: PathBuf,
    },
    /// Sign the reviewed tree using the local Git signing configuration.
    Sign {
        repo: PathBuf,
        base: String,
        snapshot: PathBuf,
        approval: String,
        /// New local branch under music-batch/.
        branch: String,
        /// Reviewed Relay Master catalog checkout.
        catalog: PathBuf,
    },
    /// Mark receipts only after a trusted candidate is reachable from the Relay main tip.
    Reconcile {
        repo: PathBuf,
        catalog: PathBuf,
        queue: PathBuf,
        commit: String,
    },
}

#[derive(Deserialize, Serialize)]
struct Batch {
    account: String,
    id: String,
    digest: String,
    entries: Value,
    received_at: u64,
}

fn export(queue: &Path) -> Result<()> {
    let db = Connection::open_with_flags(queue, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut query = db.prepare(
        "SELECT account, batch_id, digest, entries, received_at FROM pending_feedback
         WHERE repo=?1 AND branch='main' AND published_commit IS NULL ORDER BY sequence LIMIT ?2",
    )?;
    let records = query.query_map(rusqlite::params![TASTE_REPO, MAX_ROWS], |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get::<_, String>(3)?,
            r.get(4)?,
        ))
    })?;
    let mut batches = Vec::new();
    for record in records {
        let (account, id, digest, entries, received_at) = record?;
        batches.push(Batch {
            account,
            id,
            digest,
            entries: serde_json::from_str(&entries)?,
            received_at,
        });
    }
    serde_json::to_writer(std::io::stdout().lock(), &batches)?;
    Ok(())
}

struct ReviewStore {
    base: GitStore,
    changes: BTreeMap<String, Option<String>>,
}

impl TasteStore for ReviewStore {
    fn read(&self, path: &str) -> Option<String> {
        self.changes
            .get(path)
            .cloned()
            .unwrap_or_else(|| self.base.read(path))
    }

    fn list(&self, dir: &str) -> Vec<String> {
        self.base.list(dir)
    }
}

struct Candidate {
    base: Oid,
    old_tree: Oid,
    tree: Oid,
    receipts: Vec<String>,
}

impl Candidate {
    fn approval(&self) -> String {
        let data = format!("{}\n{}\n{}", self.base, self.tree, self.receipts.join("\n"));
        format!("{:x}", Sha256::digest(data))
    }
}

fn is_hex(s: &str) -> bool {
    s.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn reviewed_candidate(repo: &Repository, base: &str, snapshot: &Path) -> Result<Candidate> {
    let base = Oid::from_str(base)?;
    let published = repo
        .find_reference("refs/remotes/origin/main")
        .or_else(|_| repo.find_reference("refs/heads/main"))?
        .peel_to_commit()?;
    if base != published.id() {
        bail!("the reviewed base must equal the current local copy of the published main tip");
    }
    let data = std::fs::File::open(snapshot)?;
    if data.metadata()?.len() > 30 * 1024 * 1024 {
        bail!("queue snapshot is too large");
    }
    candidate(repo, base, serde_json::from_reader(data)?)
}

fn candidate(repo: &Repository, base_oid: Oid, batches: Vec<Batch>) -> Result<Candidate> {
    let old_tree = repo.find_commit(base_oid)?.tree()?;
    if batches.is_empty() || batches.len() > MAX_ROWS {
        bail!("expected an export with 1 to {MAX_ROWS} pending batches");
    }
    let mut store = ReviewStore {
        base: GitStore {
            repo_full: repo.path().to_path_buf(),
            branch: base_oid.to_string(),
        },
        changes: BTreeMap::new(),
    };
    let mut receipts = Vec::with_capacity(batches.len());
    for batch in batches {
        let (epoch, nonce) = batch.id.split_once('.').context("invalid receipt ID")?;
        if !taste::valid_key(&batch.account, 40)
            || epoch.parse::<u64>().is_err()
            || nonce.len() != 32
            || !is_hex(nonce)
            || batch.digest.len() != 64
            || !is_hex(&batch.digest)
        {
            bail!("invalid queue receipt");
        }
        taste::validate_queued_feedback(&batch.entries)?;
        let changes =
            taste::plan_queued_feedback(&batch.account, &batch.entries, &store, batch.received_at)?
                .changes;
        store.changes.extend(changes);
        receipts.push(format!(
            "Relay-Music-Batch: {}/{} {}",
            batch.account, batch.id, batch.digest
        ));
    }
    let mut index = Index::new()?;
    index.read_tree(&old_tree)?;
    for (path, content) in store.changes {
        match content {
            Some(content) => index.add(&IndexEntry {
                ctime: IndexTime::new(0, 0),
                mtime: IndexTime::new(0, 0),
                dev: 0,
                ino: 0,
                mode: 0o100644,
                uid: 0,
                gid: 0,
                file_size: content.len() as u32,
                id: repo.blob(content.as_bytes())?,
                flags: 0,
                flags_extended: 0,
                path: path.into_bytes(),
            })?,
            None => {
                if index.get_path(Path::new(&path), 0).is_some() {
                    index.remove_path(Path::new(&path))?;
                }
            }
        }
    }
    let tree = index.write_tree_to(repo)?;
    Ok(Candidate {
        base: base_oid,
        old_tree: old_tree.id(),
        tree,
        receipts,
    })
}

fn verify_commit(repo: &Repository, catalog: &Path, parent: Oid, commit: Oid) -> Result<()> {
    let index = catalog_policy::load_catalog_index(catalog)?;
    let record: &CatalogRepoRecord = catalog_policy::catalog_record_for_slug(&index, TASTE_REPO)
        .filter(|record| record.require_signed_history && record.publish_branch == "main")
        .context("expected a signed Music taste main policy")?;
    relay_server::git::enforce_push_range_with_catalog(
        repo.path(),
        &parent.to_string(),
        &commit.to_string(),
        "main",
        Some(record),
    )
    .map_err(anyhow::Error::msg)
}

fn reconcile(repo: &Path, catalog: &Path, queue: &Path, commit: &str) -> Result<()> {
    let repo = Repository::open_bare(repo)?;
    let oid = Oid::from_str(commit)?;
    let published = repo
        .find_reference("refs/heads/main")?
        .peel_to_commit()?
        .id();
    if oid != published && !repo.graph_descendant_of(published, oid)? {
        bail!("the signed batch is not on published main");
    }
    let commit = repo.find_commit(oid)?;
    if commit.parent_count() != 1 {
        bail!("a Music batch must have one parent");
    }
    let parent = commit.parent_id(0)?;
    verify_commit(&repo, catalog, parent, oid)?;
    let mut db = Connection::open_with_flags(queue, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(std::time::Duration::from_secs(3))?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut batches = Vec::new();
    let mut keys = std::collections::BTreeSet::new();
    for line in commit.message().context("invalid commit message")?.lines() {
        let Some(trailer) = line.strip_prefix("Relay-Music-Batch: ") else {
            continue;
        };
        let (key, digest) = trailer.split_once(' ').context("invalid receipt digest")?;
        let (account, id) = key.split_once('/').context("invalid receipt ID")?;
        if !keys.insert(key) || keys.len() > MAX_ROWS {
            bail!("duplicate or excessive Music batch receipts");
        }
        let (entries, received_at, recorded): (String, u64, Option<String>) = tx
            .query_row(
                "SELECT entries, received_at, published_commit FROM pending_feedback
             WHERE repo=?1 AND branch='main' AND account=?2 AND batch_id=?3 AND digest=?4",
                rusqlite::params![TASTE_REPO, account, id, digest],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .context("Music batch receipt does not match the queue")?;
        if recorded.as_deref().is_some_and(|id| id != oid.to_string()) {
            bail!("a queue receipt already belongs to another commit");
        }
        batches.push(Batch {
            account: account.into(),
            id: id.into(),
            digest: digest.into(),
            entries: serde_json::from_str(&entries)?,
            received_at,
        });
    }
    let expected = candidate(&repo, parent, batches)?;
    if expected.tree != commit.tree_id() {
        bail!("the published tree does not match the queued ratings");
    }
    let mut count = 0;
    for key in keys {
        let (account, id) = key.split_once('/').context("invalid receipt ID")?;
        count += tx.execute(
            "UPDATE pending_feedback SET published_commit=?1
             WHERE repo=?2 AND branch='main' AND account=?3 AND batch_id=?4
             AND published_commit IS NULL",
            rusqlite::params![oid.to_string(), TASTE_REPO, account, id],
        )?;
    }
    tx.commit()?;
    println!("Reconciled {count} batch(es)");
    Ok(())
}

fn main() -> Result<()> {
    match Args::parse().command {
        Action::Export { queue } => export(&queue),
        Action::Review {
            repo,
            base,
            snapshot,
        } => {
            let repo = Repository::open(repo)?;
            let candidate = reviewed_candidate(&repo, &base, &snapshot)?;
            let status = Command::new("git")
                .arg("--git-dir")
                .arg(repo.path())
                .args([
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    &candidate.old_tree.to_string(),
                    &candidate.tree.to_string(),
                ])
                .status()?;
            if !status.success() {
                bail!("could not display the queued ratings diff");
            }
            println!(
                "{} batch(es) awaiting publication",
                candidate.receipts.len()
            );
            println!("Approval {}", candidate.approval());
            Ok(())
        }
        Action::Sign {
            repo,
            base,
            snapshot,
            approval,
            branch,
            catalog,
        } => {
            let repo = Repository::open(repo)?;
            let Some(branch_name) = branch.strip_prefix("music-batch/") else {
                bail!("the new local branch must be under music-batch/");
            };
            if !taste::valid_key(branch_name, 80) {
                bail!("invalid candidate branch name");
            }
            let candidate = reviewed_candidate(&repo, &base, &snapshot)?;
            if candidate.approval() != approval {
                bail!("review no longer matches the base, receipts, and tree");
            }
            let message = format!(
                "Publish Music ratings batch\n\n{}\n",
                candidate.receipts.join("\n")
            );
            let result = Command::new("git")
                .arg("--git-dir")
                .arg(repo.path())
                .args([
                    "commit-tree",
                    "-S",
                    &candidate.tree.to_string(),
                    "-p",
                    &base,
                    "-m",
                    &message,
                ])
                .output()?;
            if !result.status.success() {
                bail!(
                    "local Git signing failed: {}",
                    String::from_utf8_lossy(&result.stderr).trim()
                );
            }
            let commit = Oid::from_str(std::str::from_utf8(&result.stdout)?.trim())?;
            verify_commit(&repo, &catalog, candidate.base, commit)?;
            repo.reference(
                &format!("refs/heads/{branch}"),
                commit,
                false,
                "reviewed signed ratings",
            )?;
            println!("{commit} {branch}");
            Ok(())
        }
        Action::Reconcile {
            repo,
            catalog,
            queue,
            commit,
        } => reconcile(&repo, &catalog, &queue, &commit),
    }
}
