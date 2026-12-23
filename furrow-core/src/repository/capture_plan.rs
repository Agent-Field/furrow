//! A persisted read scope binds a guard's screening to one capture.

use super::*;
use std::time::Duration;

/// Callers seal within about thirty seconds of planning. A plan this old has
/// been abandoned by a caller that re-planned, crashed, timed out or exited.
const PLAN_LIFETIME: Duration = Duration::from_secs(10 * 60);

const PLANS_DIR: &str = "capture-plans";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapturePlan {
    pub token: String,
    pub full: bool,
    /// Physical paths include the composed directory instead of its logical alias.
    pub paths: Vec<PathBuf>,
    /// Physical paths omitted because directory enumeration or metadata access was denied.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    size: u64,
    mode: u32,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Stamp {
    fn of(m: &fs::Metadata) -> Self {
        Self {
            device: m.dev(),
            inode: m.ino(),
            size: m.len(),
            mode: m.mode(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct PreparedPlan {
    root: PathBuf,
    workspace: String,
    overlay: Option<PathBuf>,
    generation: String,
    head: Option<ObjectId>,
    policy: Vec<u8>,
    changed: Option<Vec<PathBuf>>,
    full: bool,
    #[serde(default)]
    watched: bool,
    candidates: BTreeMap<PathBuf, Option<Stamp>>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    skipped: BTreeSet<PathBuf>,
    /// Physical paths a delta recaptures, the composed overlay included. Only
    /// planning reads them; a sealed plan has no use for them.
    #[serde(skip)]
    hints: Vec<PathBuf>,
}

/// Removes plans in one directory that are older than [`PLAN_LIFETIME`], and
/// temporary files a writer left before renaming them into place. A seal that
/// read its plan keeps the bytes; one that had not reads nothing and is asked
/// to re-plan. Removal is best effort: a plan that remains is only disk space.
fn prune_plans(directory: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let ours = name.starts_with(".tmp")
            || name.strip_suffix(".json").is_some_and(|token| {
                token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit())
            });
        // A modification time in the future reads as fresh.
        let expired = || {
            entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|modified| {
                    now.duration_since(modified)
                        .is_ok_and(|age| age > PLAN_LIFETIME)
                })
        };
        if ours && expired() {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Removes abandoned plans from every timeline in a store, including ones
/// that never plan again. Visits only the workspace directories and their
/// plans, never the objects.
pub fn prune_abandoned_plans(store_root: &Path) {
    let Ok(workspaces) = fs::read_dir(store_root.join("workspaces")) else {
        return;
    };
    let now = SystemTime::now();
    for workspace in workspaces.flatten() {
        prune_plans(&workspace.path().join(PLANS_DIR), now);
    }
}

impl PreparedPlan {
    /// The head the plan was made against.
    pub(super) fn head(&self) -> Option<ObjectId> {
        self.head
    }
}

impl FurrowRepository {
    /// Plans enumerate names and metadata, never file contents to be captured.
    pub fn capture_plan(&self, changed: Option<&[PathBuf]>) -> anyhow::Result<CapturePlan> {
        let _operation = crate::writer_wait::Operation::start();
        let directory = self.workspace_data_dir().join(PLANS_DIR);
        prune_plans(&directory, SystemTime::now());
        let policy = self.load_policy()?;
        let (tracked, _) = self.tracked_changes()?;
        let watched = changed.is_none() && tracked.is_some();
        let selected = self.select_tracked_changes(changed, tracked);
        let changed = selected.as_deref();
        let generation = self.store_generation()?;
        let full = changed.is_none()
            || changed
                .is_some_and(|paths| paths.iter().any(|p| capture_rules_changed(&self.root, p)))
            || !self.index_matches_head(&*self.open_path_index()?, &generation, &policy)?;
        let full = full || self.delta_needs_link_walk(changed.unwrap_or_default(), &policy)?;
        let mut prepared = PreparedPlan {
            root: self.root.clone(),
            workspace: self.workspace_id.clone(),
            overlay: self.overlay.as_ref().map(|o| o.source().to_owned()),
            generation,
            head: self.store.workspace_head(&self.workspace_id)?,
            policy: self.plan_policy_identity()?,
            changed: if full {
                None
            } else {
                changed.map(|p| p.to_vec())
            },
            full,
            watched,
            candidates: BTreeMap::new(),
            skipped: BTreeSet::new(),
            hints: Vec::new(),
        };
        if full {
            self.plan_directory(&self.root, &policy, &mut prepared)?;
        } else {
            let mut hints = Vec::new();
            for path in self.with_overlay_path(changed.unwrap_or_default()) {
                let absolute = if path.is_absolute() {
                    path
                } else {
                    self.root.join(path)
                };
                if let Some(relative) = self.logical_path(&absolute) {
                    if relative.is_empty() {
                        return self.capture_plan(None);
                    }
                    validate_relative_path(&relative)?;
                    if !is_identity_path(&relative) && !policy.excludes_bytes(&relative) {
                        hints.push(self.physical_path(&relative)?);
                    }
                }
            }
            prepared.hints = hints.clone();
            for hint in hints {
                self.plan_path(&hint, &policy, &mut prepared)?;
            }
        }
        // Consistent database backups can also read sidecars even when only another file changed.
        for database in self.sqlite_candidates(&policy)? {
            self.plan_path(&database, &policy, &mut prepared)?;
            for suffix in ["-wal", "-shm", "-journal"] {
                let mut name = database.as_os_str().to_owned();
                name.push(suffix);
                self.plan_path(&PathBuf::from(name), &policy, &mut prepared)?;
            }
        }
        let bytes = serde_json::to_vec(&prepared)?;
        let token = blake3::hash(&bytes).to_hex().to_string();
        fs::create_dir_all(&directory)?;
        // Replacing a complete file is sufficient: plans are disposable and never authoritative state.
        let mut temporary = tempfile::NamedTempFile::new_in(&directory)?;
        temporary.write_all(&bytes)?;
        crate::platform::rename(temporary.path(), directory.join(format!("{token}.json")))?;
        Ok(CapturePlan {
            token,
            full,
            paths: prepared.candidates.into_keys().collect(),
            skipped: prepared.skipped.into_iter().collect(),
        })
    }

    pub fn seal_plan(
        &mut self,
        label: Option<String>,
        trigger: SnapshotTrigger,
        token: &str,
    ) -> anyhow::Result<ObjectId> {
        let _operation = crate::writer_wait::Operation::start();
        anyhow::ensure!(
            token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid capture plan token"
        );
        let path = self
            .workspace_data_dir()
            .join(PLANS_DIR)
            .join(format!("{token}.json"));
        let bytes = fs::read(&path).context("capture plan is absent; re-plan")?;
        anyhow::ensure!(
            blake3::hash(&bytes).to_hex().as_str() == token,
            "capture plan token mismatch; re-plan"
        );
        let plan: PreparedPlan = serde_json::from_slice(&bytes)?;
        anyhow::ensure!(
            plan.root == self.root
                && plan.workspace == self.workspace_id
                && plan.overlay == self.overlay.as_ref().map(|o| o.source().to_owned())
                && plan.generation == self.store_generation()?
                && plan.head == self.store.workspace_head(&self.workspace_id)?
                && plan.policy == self.plan_policy_identity()?,
            "capture plan is stale; re-plan"
        );
        if !plan.full {
            let (dirty, _) = self.tracked_changes()?;
            if plan.watched {
                anyhow::ensure!(
                    self.change_tracker.borrow().is_some(),
                    "capture plan needs its watcher; re-plan"
                );
                let dirty = dirty.context("watcher needs a full capture; re-plan")?;
                let covered = plan.changed.as_deref().unwrap_or_default();
                anyhow::ensure!(
                    dirty.iter().all(|path| covered.iter().any(|p| {
                        let p = if p.is_absolute() {
                            p.clone()
                        } else {
                            self.root.join(p)
                        };
                        path.starts_with(p)
                    })),
                    "new changes outside capture plan; re-plan"
                );
            }
        }
        let changed = plan.changed.clone();
        *self.capture_scope.borrow_mut() = Some(plan);
        let result = self.seal(label, trigger, changed.as_deref());
        self.capture_scope.borrow_mut().take();
        let _ = fs::remove_file(path);
        result
    }

    pub(super) fn plan_policy_identity(&self) -> anyhow::Result<Vec<u8>> {
        let own = fs::read(self.root.join(".furrowpolicy")).unwrap_or_default();
        let composed = self
            .overlay
            .as_ref()
            .map(|o| fs::read(o.source().join(".furrowpolicy")).unwrap_or_default());
        let git = if CapturePolicy::load(&self.root)?.uses_gitignore()
            || self
                .overlay
                .as_ref()
                .map(|o| CapturePolicy::load(o.source()).map(|p| p.uses_gitignore()))
                .transpose()?
                .unwrap_or(false)
        {
            crate::gitignore::control_identity(&self.root)?
        } else {
            Vec::new()
        };
        Ok(blake3::hash(&serde_json::to_vec(&(own, composed, git))?)
            .as_bytes()
            .to_vec())
    }

    fn plan_path(
        &self,
        path: &Path,
        policy: &CapturePolicy,
        plan: &mut PreparedPlan,
    ) -> anyhow::Result<()> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                if !self.may_skip_denied(path, plan)? {
                    return Err(anyhow::Error::new(e).context(denied_but_captured(path)));
                }
                plan.skipped.insert(path.to_owned());
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        };
        let directory = metadata.is_dir() && !metadata.file_type().is_symlink();
        plan.candidates
            .insert(path.to_owned(), (!directory).then(|| Stamp::of(&metadata)));
        if directory {
            self.plan_directory(path, policy, plan)?;
        }
        Ok(())
    }

    fn plan_directory(
        &self,
        path: &Path,
        policy: &CapturePolicy,
        plan: &mut PreparedPlan,
    ) -> anyhow::Result<()> {
        let result = self.plan_directory_children(path, policy, plan);
        match result {
            Err(error)
                if error.downcast_ref::<DeniedButCaptured>().is_none()
                    && error
                        .downcast_ref::<crate::sorted_dir::SpillError>()
                        .is_none()
                    && error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied) =>
            {
                if !self.may_skip_denied(path, plan)? {
                    return Err(error.context(denied_but_captured(path)));
                }
                // An enumeration error can occur after some children were visited.
                plan.candidates
                    .retain(|candidate, _| !candidate.starts_with(path));
                plan.skipped.insert(path.to_owned());
                Ok(())
            }
            result => result,
        }
    }

    /// Whether a permission-denied path may be left out of this plan.
    ///
    /// Leaving out a path the head snapshot already holds would record it as
    /// deleted whenever the capture rebuilds the tree around it, and rewinding
    /// to that snapshot would delete the real files. A full capture rebuilds
    /// everything, and a delta rebuilds every directory it recaptures, so such a
    /// path fails the plan, as every denied path did before skipping existed.
    /// Only a path no snapshot has captured (a privacy-protected folder, say)
    /// is skipped freely.
    ///
    /// The one exception is a delta's own hint with no other hint above it: the
    /// capture leaves that path's previous entry and its link rows alone.
    fn may_skip_denied(&self, path: &Path, plan: &PreparedPlan) -> anyhow::Result<bool> {
        if !plan.full {
            let named = plan.hints.iter().any(|hint| hint == path);
            let recaptured_from_above = plan
                .hints
                .iter()
                .any(|hint| hint != path && path.starts_with(hint));
            if named && !recaptured_from_above {
                return Ok(true);
            }
        }
        let Some(head) = plan.head else {
            return Ok(true);
        };
        let Some(relative) = self.logical_path(path) else {
            return Ok(true);
        };
        if relative.is_empty() {
            return Ok(false);
        }
        let snapshot: Snapshot = self.store.read_struct(&head, ObjectKind::Snapshot)?;
        Ok(self
            .lookup_tree_path(&snapshot.root_tree, &relative)?
            .is_none())
    }

    fn plan_directory_children(
        &self,
        path: &Path,
        policy: &CapturePolicy,
        plan: &mut PreparedPlan,
    ) -> anyhow::Result<()> {
        let relative = self
            .logical_path(path)
            .context("plan directory outside tree")?;
        let children = match self.tracked_children(path, &relative, policy) {
            Some(names) => names,
            None => self.children(path)?,
        };
        for name in children {
            let child = self.child_path(path, &name?);
            if child.starts_with(self.store.root()) || child == self.root.join(".furrow") {
                continue;
            }
            let relative = self
                .logical_path(&child)
                .context("plan path outside tree")?;
            if is_identity_path(&relative) || policy.excludes_bytes(&relative) {
                continue;
            }
            self.plan_path(&child, policy, plan)?;
        }
        Ok(())
    }

    /// SQLite opens journal names internally, so backups read an isolated copy of verified captured bytes.
    pub(super) fn stage_captured_database(
        &self,
        source: &Path,
        temp_dir: &Path,
    ) -> anyhow::Result<tempfile::TempDir> {
        fs::create_dir_all(temp_dir)?;
        let staged = tempfile::tempdir_in(temp_dir)?;
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut name = source.as_os_str().to_owned();
            name.push(suffix);
            let path = PathBuf::from(name);
            match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
                Ok(_) => {}
            }
            let blob = self.read_file_guarded(&path, true)?.blob;
            let blob: Blob = self.store.read_struct(&blob, ObjectKind::Blob)?;
            let mut output = File::create(staged.path().join(format!("db{suffix}")))?;
            for chunk in blob.chunks {
                output.write_all(&self.store.read_bytes(&chunk.id, ObjectKind::Chunk)?)?;
            }
        }
        Ok(staged)
    }

    pub(super) fn check_capture_path(
        &self,
        path: &Path,
        metadata: &fs::Metadata,
    ) -> anyhow::Result<()> {
        if path.starts_with(self.store.root()) {
            return Ok(());
        }
        let scope = self.capture_scope.borrow();
        let Some(plan) = scope.as_ref() else {
            return Ok(());
        };
        match plan.candidates.get(path) {
            Some(None) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(()),
            Some(Some(stamp)) if *stamp == Stamp::of(metadata) => Ok(()),
            _ => bail!("capture plan no longer covers {}; re-plan", path.display()),
        }
    }

    pub(super) fn skipped_capture_path(&self, path: &Path) -> bool {
        self.capture_scope
            .borrow()
            .as_ref()
            .is_some_and(|plan| plan.skipped.iter().any(|skipped| path.starts_with(skipped)))
    }
}

/// Rides on the error of a denied path the plan cannot leave out. The
/// directories above it see the marker and pass the error up, so none of them
/// takes it for a denied listing of its own and skips itself.
#[derive(Debug)]
struct DeniedButCaptured(String);

impl std::fmt::Display for DeniedButCaptured {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn denied_but_captured(path: &Path) -> DeniedButCaptured {
    DeniedButCaptured(format!(
        "{} is unreadable but an earlier snapshot captured it; skipping it would record it as deleted. Restore access and plan again",
        path.display()
    ))
}
