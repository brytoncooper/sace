//! Reading `sace.toml` from a snapshot (never from the host checkout) and the commit check.
//!
//! `sace.toml` is an ordinary container: the built-in `config` adapter (or the `text`
//! passthrough) imports it, and its text is projected back from the snapshot's members here.

use super::{CONFIG_PATH, ConfigIssue, RepoConfig};
use sace_engine::{CommitEngine, LanguageAdapter, MemberIndex, ObjectStore, TxHandle};
use sace_model::{ContainerId, Snapshot};
use std::collections::{BTreeMap, BTreeSet};

/// Why a snapshot's `sace.toml` could not be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    /// The store or the projection failed.
    Read(String),
    /// The file is there but invalid.
    Invalid(Vec<ConfigIssue>),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Read(e) => write!(f, "cannot read {CONFIG_PATH}: {e}"),
            Self::Invalid(issues) => f.write_str(&super::render_issues(CONFIG_PATH, issues)),
        }
    }
}

/// Text of `snap`'s container `cid`, projected by the adapter of its language (`config` or
/// `text`, the two built-ins that can import a `.toml` file).
pub fn project_text(snap: &Snapshot, cid: &ContainerId) -> Result<String, String> {
    let ctr = snap
        .containers
        .get(cid)
        .ok_or_else(|| format!("container `{cid}` not found"))?;
    let config = sace_adapter_config::ConfigAdapter::new();
    let text = sace_adapter_text::TextAdapter::new();
    let adapter: &dyn LanguageAdapter = match ctr.language.as_str() {
        "config" => &config,
        sace_adapter_text::LANGUAGE => &text,
        other => {
            return Err(format!(
                "`{}` is imported as `{other}`; it must be imported by the built-in `config` \
                 adapter (register `--adapter config=builtin`)",
                ctr.path_meta
            ));
        }
    };
    let projected = MemberIndex::new(snap).project(adapter, cid)?;
    projected
        .files
        .get(&ctr.path_meta)
        .or_else(|| projected.files.values().next())
        .cloned()
        .ok_or_else(|| format!("projection of `{}` produced no text", ctr.path_meta))
}

/// Container `cid` of `snapshot_id` as a mini snapshot holding only it and its live members
/// (O(file), never the whole graph).
fn container_snapshot(
    store: &dyn ObjectStore,
    snapshot_id: &str,
    cid: &ContainerId,
) -> Result<Snapshot, String> {
    let containers = store
        .get_containers_in_snapshot(snapshot_id, &BTreeSet::from([cid.clone()]))
        .map_err(|e| e.to_string())?;
    let members = store
        .container_members_in_snapshot(snapshot_id, cid)
        .map_err(|e| e.to_string())?;
    let symbols: BTreeMap<_, _> = members
        .into_iter()
        .map(|sv| (sv.symbol_id.clone(), sv))
        .collect();
    Ok(Snapshot::from_maps(symbols, containers))
}

/// Text of `sace.toml` in `snapshot_id` (`None` when the snapshot has none).
pub fn read_text(store: &dyn ObjectStore, snapshot_id: &str) -> Result<Option<String>, String> {
    let Some(cid) = store
        .find_container_by_path_in_snapshot(snapshot_id, CONFIG_PATH)
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let snap = container_snapshot(store, snapshot_id, &cid)?;
    project_text(&snap, &cid).map(Some)
}

/// The validated `sace.toml` of `snapshot_id` (`None` when there is none: auto-detection).
pub fn load(store: &dyn ObjectStore, snapshot_id: &str) -> Result<Option<RepoConfig>, LoadError> {
    match read_text(store, snapshot_id).map_err(LoadError::Read)? {
        None => Ok(None),
        Some(text) => RepoConfig::parse(&text)
            .map(Some)
            .map_err(LoadError::Invalid),
    }
}

/// [`load`] at the head of `ref_name`.
pub fn load_at_ref(
    store: &dyn ObjectStore,
    ref_name: &str,
) -> Result<Option<RepoConfig>, LoadError> {
    let snapshot_id = head_snapshot(store, ref_name).map_err(LoadError::Read)?;
    load(store, &snapshot_id)
}

/// [`load`] of an in-memory snapshot (an import result).
pub fn load_from(snap: &Snapshot) -> Result<Option<RepoConfig>, LoadError> {
    let Some(cid) = snap
        .containers
        .values()
        .find(|c| c.path_meta == CONFIG_PATH)
        .map(|c| c.container_id.clone())
    else {
        return Ok(None);
    };
    let text = project_text(snap, &cid).map_err(LoadError::Read)?;
    RepoConfig::parse(&text)
        .map(Some)
        .map_err(LoadError::Invalid)
}

fn head_snapshot(store: &dyn ObjectStore, ref_name: &str) -> Result<String, String> {
    let head = store.get_ref(ref_name).map_err(|e| e.to_string())?;
    Ok(store
        .get_commit(&head)
        .map_err(|e| e.to_string())?
        .snapshot_id)
}

/// Where `sace.toml` stands after an open transaction commits.
enum TxConfig {
    /// Neither `HEAD` nor the tx has one.
    Absent,
    /// The tx deletes or moves it away (the repo goes back to auto-detection).
    Removed,
    /// Container `cid` holds it after the commit; `edited`: the tx changes its text or creates it.
    Present { cid: ContainerId, edited: bool },
}

/// Text of `cid` as open tx `tx` stages it (`tx.base` + staged writes).
fn staged_text(
    store: &dyn ObjectStore,
    engine: &CommitEngine,
    tx: &TxHandle,
    cid: &ContainerId,
) -> Result<String, String> {
    let overlay = engine
        .tx_overlay_closure(store, tx.tx_id, &BTreeSet::from([cid.clone()]))
        .map_err(|e| e.to_string())?;
    project_text(&overlay, cid)
}

/// Outcome of a passing [`check_commit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitCheck {
    /// The commit adds, edits, moves or deletes `sace.toml`.
    pub config_changed: bool,
}

/// Re-check `sace.toml` against what open tx `tx` would commit onto the current head of
/// `tx.target_ref`. Refused (every issue names its key):
///
/// - the commit creates or edits `sace.toml` and the result is invalid or names a path the
///   resulting snapshot does not hold;
/// - the commit leaves an unedited `sace.toml` naming a path that held something before the
///   commit and no longer does (renaming `frontend/` while `adapters[0].root = "frontend"`).
///
/// A problem that predates the commit and that the commit does not touch is not charged to it
/// (`doctor --runtime` and `repo config check` report it). A repo without `sace.toml` costs one
/// indexed path lookup; a tx without container operations that leaves `sace.toml` alone costs
/// the same.
pub fn check_commit(
    store: &dyn ObjectStore,
    engine: &CommitEngine,
    tx: &TxHandle,
) -> Result<CommitCheck, Vec<ConfigIssue>> {
    let read = |e: String| {
        vec![ConfigIssue::new(
            "",
            format!("cannot check {CONFIG_PATH}: {e}"),
        )]
    };
    let head = head_snapshot(store, &tx.target_ref).map_err(read)?;
    let head_cid = store
        .find_container_by_path_in_snapshot(&head, CONFIG_PATH)
        .map_err(|e| read(e.to_string()))?;
    let state = tx_config_state(tx, head_cid.as_ref());
    let has_container_ops = !tx.container_writes.is_empty() || !tx.deleted_containers.is_empty();
    let (cid, edited) = match state {
        TxConfig::Absent => {
            return Ok(CommitCheck {
                config_changed: false,
            });
        }
        TxConfig::Removed => {
            return Ok(CommitCheck {
                config_changed: true,
            });
        }
        TxConfig::Present { cid, edited } => (cid, edited),
    };
    if !edited && !has_container_ops {
        return Ok(CommitCheck {
            config_changed: false,
        });
    }
    let text = if edited {
        staged_text(store, engine, tx, &cid)
    } else {
        container_snapshot(store, &head, &cid).and_then(|s| project_text(&s, &cid))
    }
    .map_err(read)?;
    let config = match RepoConfig::parse(&text) {
        Ok(config) => config,
        // An unedited file that was already invalid is not this commit's doing.
        Err(_) if !edited => {
            return Ok(CommitCheck {
                config_changed: false,
            });
        }
        Err(issues) => return Err(issues),
    };
    let head_paths = store
        .container_paths_in_snapshot(&head)
        .map_err(|e| read(e.to_string()))?;
    let after = paths_after(store, &head, &head_paths, tx).map_err(read)?;
    let dangling = config.dangling_paths(&after);
    let charged: Vec<ConfigIssue> = if edited {
        dangling
    } else {
        let before: BTreeSet<String> = config
            .dangling_paths(&head_paths)
            .into_iter()
            .map(|i| i.key)
            .collect();
        dangling
            .into_iter()
            .filter(|i| !before.contains(&i.key))
            .collect()
    };
    if charged.is_empty() {
        Ok(CommitCheck {
            config_changed: edited,
        })
    } else {
        Err(charged)
    }
}

fn tx_config_state(tx: &TxHandle, head_cid: Option<&ContainerId>) -> TxConfig {
    let staged = tx
        .container_writes
        .iter()
        .find(|(cid, c)| c.path_meta == CONFIG_PATH && !tx.deleted_containers.contains(*cid))
        .map(|(cid, _)| cid.clone());
    if let Some(cid) = staged {
        let edited = head_cid != Some(&cid) || container_text_touched(tx, &cid);
        return TxConfig::Present { cid, edited };
    }
    let Some(cid) = head_cid else {
        return TxConfig::Absent;
    };
    let moved_away = tx
        .container_writes
        .get(cid)
        .is_some_and(|c| c.path_meta != CONFIG_PATH);
    if tx.deleted_containers.contains(cid) || moved_away {
        return TxConfig::Removed;
    }
    TxConfig::Present {
        cid: cid.clone(),
        edited: container_text_touched(tx, cid),
    }
}

/// Whether `tx` stages a member write or an order change in container `cid`.
fn container_text_touched(tx: &TxHandle, cid: &str) -> bool {
    tx.order_touched.contains(cid) || tx.writes.values().any(|sv| sv.container_id == cid)
}

/// Every container path after `tx` commits onto `head`: `head_paths` minus deleted and moved
/// containers, plus created and moved-to paths.
fn paths_after(
    store: &dyn ObjectStore,
    head: &str,
    head_paths: &BTreeSet<String>,
    tx: &TxHandle,
) -> Result<BTreeSet<String>, String> {
    let ids: BTreeSet<ContainerId> = tx
        .container_writes
        .keys()
        .chain(tx.deleted_containers.iter())
        .cloned()
        .collect();
    let at_head = store
        .get_containers_in_snapshot(head, &ids)
        .map_err(|e| e.to_string())?;
    let mut out = head_paths.clone();
    for c in at_head.values() {
        out.remove(&c.path_meta);
    }
    for (cid, c) in &tx.container_writes {
        if !tx.deleted_containers.contains(cid) {
            out.insert(c.path_meta.clone());
        }
    }
    Ok(out)
}

/// The `sace.toml` an open tx sees (`tx.base` + its staged edits).
pub fn load_in_tx(
    store: &dyn ObjectStore,
    engine: &CommitEngine,
    tx: &TxHandle,
) -> Result<Option<RepoConfig>, LoadError> {
    let base_cid = store
        .find_container_by_path_in_snapshot(&tx.base_snapshot_id, CONFIG_PATH)
        .map_err(|e| LoadError::Read(e.to_string()))?;
    let cid = match tx_config_state(tx, base_cid.as_ref()) {
        TxConfig::Absent | TxConfig::Removed => return Ok(None),
        TxConfig::Present { cid, edited: false } if base_cid.as_ref() == Some(&cid) => {
            return load(store, &tx.base_snapshot_id);
        }
        TxConfig::Present { cid, .. } => cid,
    };
    let text = staged_text(store, engine, tx, &cid).map_err(LoadError::Read)?;
    RepoConfig::parse(&text)
        .map(Some)
        .map_err(LoadError::Invalid)
}
