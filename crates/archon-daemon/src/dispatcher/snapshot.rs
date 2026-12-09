//! The planner's input: the store's snapshot completed with what only the
//! daemon knows (caps, per-repository caps, pending spawns, fan-outs).

use std::collections::BTreeMap;

use archon_core::catalog::StageKind;
use archon_core::config::Config;
use archon_core::error::ArchonError;
use archon_core::id::{QueueItemId, RepoId};
use archon_core::model_tier::ModelCatalog;
use archon_core::plan_origin::TierMove;
use archon_core::queue::{Caps, QueueItem, QueueState};
use archon_core::quota::QuotaView;
use archon_core::repo::Repo;
use archon_pipeline::{Catalog, PipelineSpec};
use archon_queue::DispatchSnapshot;
use archon_queue::dispatch::{ModelHold, ModelHoldKind, PendingSpawn, QueuedCandidate};

use crate::context::DaemonContext;
use crate::executor::RunTable;
use crate::readers::{ReadOn, ReadStore};
use crate::resolve::{self, RepoEnv};

/// Called with the run table held, so pending spawns match the drivers.
/// `envs` was read before the table was taken (`Envs::prefetch`).
pub(super) async fn build(
    ctx: &DaemonContext,
    on: ReadOn,
    table: &RunTable,
    caps: Caps,
    mut envs: Envs,
    catalog: &ModelCatalog,
) -> Result<DispatchSnapshot, ArchonError> {
    let now = archon_core::now();
    let mut snapshot = {
        let store = ctx.read_on(on).await?;
        let mut snapshot = store.dispatch_snapshot(now)?;
        if !ctx.config.limits.count_estimated_cost {
            (snapshot.spend_today_usd, snapshot.spend_total_usd) =
                store.spend_totals(now, false)?;
        }
        snapshot.pending_spawns = pending_spawns(&store, table)?;
        snapshot
    };
    snapshot.caps = caps;
    snapshot.low_disk = ctx.disk.holding();
    snapshot.host_load = ctx.host.hold();
    snapshot.draining = ctx.ops.draining();
    for candidate in &mut snapshot.queued {
        envs.read_late(ctx, on, candidate.repo.as_ref(), true)
            .await?;
        (candidate.first_stage_agents, candidate.gang) = envs.first_stage(candidate);
    }
    for spawn in &snapshot.pending_spawns {
        envs.read_late(ctx, on, spawn.repo.as_ref(), false).await?;
    }
    let items = holdable(ctx, on, &snapshot, &envs, now).await?;
    model_holds(ctx, on, table, &mut snapshot, catalog, &items, &envs).await?;
    quota_holds(ctx, table, &mut snapshot, &envs, catalog, &items)?;
    snapshot.repo_caps = envs.repo_caps();
    snapshot.repo_max_per_repo = crate::settings::mirror(ctx)
        .repos
        .iter()
        .filter_map(|(id, settings)| settings.max_per_repo.map(|limit| (id.clone(), limit)))
        .collect();
    snapshot.repo_budgets_enabled = crate::settings::mirror(ctx)
        .repos
        .iter()
        .filter_map(|(id, settings)| {
            settings
                .budgets_enabled
                .map(|enabled| (id.clone(), enabled))
        })
        .collect();
    assert!(snapshot.queued.iter().all(|q| q.first_stage_agents > 0));
    Ok(snapshot)
}

async fn model_holds(
    ctx: &DaemonContext,
    on: ReadOn,
    table: &RunTable,
    snapshot: &mut DispatchSnapshot,
    catalog: &ModelCatalog,
    items: &BTreeMap<QueueItemId, QueueItem>,
    envs: &Envs,
) -> Result<(), ArchonError> {
    let store = ctx.read_on(on).await?;
    let read = ModelReads {
        ctx,
        store: &store,
        catalog,
        items,
        envs,
        global: RepoEnv::new(None)?,
    };
    for candidate in &mut snapshot.queued {
        candidate.model_hold = read.queued(candidate)?;
    }
    for spawn in &mut snapshot.pending_spawns {
        spawn.model_hold = read.pending(table, spawn)?;
    }
    Ok(())
}

struct ModelReads<'a> {
    ctx: &'a DaemonContext,
    store: &'a archon_queue::Store,
    catalog: &'a ModelCatalog,
    items: &'a BTreeMap<QueueItemId, QueueItem>,
    envs: &'a Envs,
    global: RepoEnv,
}

impl ModelReads<'_> {
    fn env(&self, repo: Option<&RepoId>) -> Option<&RepoEnv> {
        match repo {
            Some(id) => self.envs.configs.get(id).and_then(Option::as_ref),
            None => Some(&self.global),
        }
    }

    fn queued(&self, candidate: &QueuedCandidate) -> Result<Option<ModelHold>, ArchonError> {
        if let Some(reason) = self.catalog.not_ready_reason() {
            return Ok(Some(ModelHold {
                reason: reason.to_owned(),
                kind: ModelHoldKind::CatalogUnavailable,
            }));
        }
        let Some(stored) = self.items.get(&candidate.item) else {
            return Ok(None);
        };
        let projected = self.as_run_reads(stored)?;
        let item = projected.as_ref().unwrap_or(stored);
        if let Some(reason) = invalid_pin(item, self.catalog, TierMove::Dispatch) {
            return Ok(Some(ModelHold {
                reason,
                kind: ModelHoldKind::InvalidPin,
            }));
        }
        if !item.model_plan.needs_catalog_repair(&item.id, self.catalog) {
            return Ok(None);
        }
        let (Some(env), Some(spec)) = (
            self.env(item.repo.as_ref()),
            self.envs.shaped_spec(self.store, item)?,
        ) else {
            return Ok(None);
        };
        hold_error(
            (item, TierMove::Dispatch),
            self.catalog,
            crate::executor::model_catalog::repair_item(
                self.ctx,
                self.store,
                item,
                self.catalog,
                env,
                &spec,
            ),
        )
    }

    /// A plan as its run reads it, minus a 1.0 plan's retired ship entry.
    fn as_run_reads(&self, item: &QueueItem) -> Result<Option<QueueItem>, ArchonError> {
        if !item
            .model_plan
            .0
            .contains_key(archon_pipeline::spec::RETIRED_SHIP_STAGE)
        {
            return Ok(None);
        }
        let Some(spec) = self.envs.shaped_spec(self.store, item)? else {
            return Ok(None);
        };
        let mut read = item.clone();
        let dropped = spec.drop_retired_ship(&mut read.model_plan, read.model_reasons.as_mut());
        Ok(dropped.then_some(read))
    }

    fn pending(
        &self,
        table: &RunTable,
        spawn: &PendingSpawn,
    ) -> Result<Option<ModelHold>, ArchonError> {
        if let Some(reason) = self.catalog.not_ready_reason() {
            return Ok(Some(ModelHold {
                reason: reason.to_owned(),
                kind: ModelHoldKind::CatalogUnavailable,
            }));
        }
        let (Some(item), Some(plans), Some(driver)) = (
            self.items.get(&spawn.item),
            table.pending.get(&spawn.run),
            table.drivers.get(&spawn.run),
        ) else {
            return Ok(None);
        };
        let Some(env) = self.env(item.repo.as_ref()) else {
            return Ok(None);
        };
        hold_error(
            (item, TierMove::InRun),
            self.catalog,
            crate::executor::model_catalog::repair_pending(
                self.ctx,
                self.store,
                item,
                plans,
                self.catalog,
                env,
                driver.spec(),
            ),
        )
    }
}

fn hold_error<T>(
    (item, when): (&QueueItem, TierMove),
    catalog: &ModelCatalog,
    result: Result<T, ArchonError>,
) -> Result<Option<ModelHold>, ArchonError> {
    match result {
        Ok(_) => Ok(None),
        Err(error) if error.is_store() => Err(error),
        Err(error) => {
            let kind = if catalog.not_ready_reason().is_some() {
                ModelHoldKind::CatalogUnavailable
            } else if invalid_pin(item, catalog, when).is_some() {
                ModelHoldKind::InvalidPin
            } else {
                ModelHoldKind::NoReplacement
            };
            Ok(Some(ModelHold {
                reason: error.to_string(),
                kind,
            }))
        }
    }
}

/// The first choice of `item` the catalog refuses that the daemon may not
/// replace at `when`: at dispatch a pinned tier's model resolves again.
pub(crate) fn invalid_pin(
    item: &QueueItem,
    catalog: &ModelCatalog,
    when: TierMove,
) -> Option<String> {
    if catalog.not_ready_reason().is_some() {
        return None;
    }
    let origins = item.model_plan.origins(&item.id);
    // The acceptance entry is a placeholder its judge selection replaces.
    let executed = item
        .model_plan
        .0
        .iter()
        .filter(|(key, _)| key.as_str() != archon_pipeline::acceptance::STAGE);
    for (key, choices) in executed {
        let slots = &origins[key];
        assert_eq!(choices.len(), slots.len(), "an origin per choice");
        for (choice, origin) in choices.iter().zip(slots) {
            if !origin.may_replace(when)
                && let Err(error) = catalog.check(&choice.model)
            {
                return Some(format!("{key}: {error}"));
            }
        }
    }
    None
}

/// Each queued candidate's and pending spawn's quota hold, from the configs
/// and pipelines this pass read; none unless some provider is out of quota.
fn quota_holds(
    ctx: &DaemonContext,
    table: &RunTable,
    snapshot: &mut DispatchSnapshot,
    envs: &Envs,
    catalog: &ModelCatalog,
    items: &BTreeMap<QueueItemId, QueueItem>,
) -> Result<(), ArchonError> {
    let Some(view) = crate::quota::view(ctx).filter(QuotaView::any_exhausted) else {
        return Ok(());
    };
    let global = RepoEnv::new(None)?;
    let env_of = |repo: Option<&RepoId>| match repo {
        Some(id) => envs.configs.get(id).and_then(Option::as_ref),
        None => Some(&global),
    };
    let read = (catalog, &view);
    for candidate in &mut snapshot.queued {
        let pipelines = envs.catalogs.get(&candidate.repo).and_then(Option::as_ref);
        let item = items
            .get(&candidate.item)
            .filter(|i| i.state.kind() == "queued");
        // An item no longer queued, or whose files do not load, is not held.
        let (Some(item), Some(env), Some(pipelines)) =
            (item, env_of(candidate.repo.as_ref()), pipelines)
        else {
            continue;
        };
        candidate.quota_hold = crate::quota::item_hold(ctx, (env, pipelines), item, read);
    }
    for spawn in &mut snapshot.pending_spawns {
        let (Some(item), Some(env), Some(driver), Some(plans)) = (
            items.get(&spawn.item),
            env_of(spawn.repo.as_ref()),
            table.drivers.get(&spawn.run),
            table.pending.get(&spawn.run),
        ) else {
            continue;
        };
        let pending = (item, driver.spec().as_ref(), plans.as_slice());
        spawn.quota_hold = crate::quota::spawn_hold(ctx, env, pending, read);
    }
    debug_assert!(
        (snapshot.queued.iter())
            .filter(|c| c.quota_hold.is_some())
            .all(|c| items
                .get(&c.item)
                .is_some_and(|i| i.state.kind() == "queued")),
        "only queued items are held"
    );
    Ok(())
}

/// Items as admission reads them. Persist legacy review cleanup on the writer
/// before deriving any holds. A read-only view projects that same cleanup.
async fn holdable(
    ctx: &DaemonContext,
    on: ReadOn,
    snapshot: &DispatchSnapshot,
    envs: &Envs,
    now: archon_core::Timestamp,
) -> Result<BTreeMap<QueueItemId, QueueItem>, ArchonError> {
    let mut store = ctx.read_on(on).await?;
    let ids = snapshot
        .queued
        .iter()
        .map(|candidate| &candidate.item)
        .chain(snapshot.pending_spawns.iter().map(|spawn| &spawn.item));
    let mut items = BTreeMap::new();
    for id in ids {
        if let std::collections::btree_map::Entry::Vacant(entry) = items.entry(id.clone()) {
            let mut item = store.item(id)?;
            if normalize_queued_review(&store, envs, &mut item, now)?
                && on == ReadOn::Writer
                && let ReadStore::Writer(writer) = &mut store
            {
                writer.update_item(&item)?;
            }
            entry.insert(item);
        }
    }
    Ok(items)
}

fn normalize_queued_review(
    store: &archon_queue::Store,
    envs: &Envs,
    item: &mut QueueItem,
    now: archon_core::Timestamp,
) -> Result<bool, ArchonError> {
    let reviewer_key = |key: &String| key.ends_with(archon_core::model::REVIEWERS_KEY_SUFFIX);
    if item.state != QueueState::Queued
        || (item.autonomy.review == archon_core::autonomy::ReviewLevel::None
            && !item.model_plan.0.keys().any(reviewer_key)
            && item.model_plan.fault(&item.id).is_none()
            && !item
                .model_reasons
                .as_ref()
                .is_some_and(|r| r.keys().any(reviewer_key)))
    {
        return Ok(false);
    }
    let Some(base) = envs.base_spec(item) else {
        return Ok(false);
    };
    let shape_key = archon_queue::store::keys::item_shape(&item.id);
    if !base.forbids_item_review() && store.kv_get(&shape_key)?.is_none() {
        return Ok(false);
    }
    let Some(spec) = envs.shaped_spec(store, item)? else {
        return Ok(false);
    };
    let Some(dropped) = crate::knobs::drop_unheld_review(&spec, item, now)? else {
        return Ok(false);
    };
    item.updated_at = now.max(item.updated_at);
    tracing::debug!(item = %item.id, dropped = ?dropped.level, "normalized legacy review for admission");
    Ok(true)
}

/// Spawns drivers emitted that the dispatcher has not admitted yet.
fn pending_spawns(
    store: &archon_queue::Store,
    table: &RunTable,
) -> Result<Vec<PendingSpawn>, ArchonError> {
    let mut out = Vec::with_capacity(table.pending.len());
    for (run_id, plans) in &table.pending {
        if plans.is_empty() {
            continue;
        }
        let run = store.run(run_id)?;
        if run.state.is_terminal() {
            continue;
        }
        let item = store.item(&run.item)?;
        assert!(
            plans
                .iter()
                .all(|p| p.team.is_some() == plans[0].team.is_some()),
            "a team's spawns are pending alone"
        );
        let micros = item.created_at.timestamp_micros();
        assert!(micros >= 0, "items are created after 1970");
        out.push(PendingSpawn {
            run: run.id,
            item: item.id,
            repo: item.repo,
            pipeline: run.pipeline,
            priority: item.priority,
            item_created_seq: micros as u64,
            wanted: u32::try_from(plans.len()).expect("a fan-out fits in u32"),
            gang: plans.iter().any(|p| p.team.is_some()),
            quota_hold: None,
            model_hold: None,
        });
    }
    Ok(out)
}

/// Reads a repository's pipeline catalog: `RepoEnv::catalog`, or a
/// counting stand-in in tests.
type Discover = fn(&RepoEnv) -> Result<Catalog, ArchonError>;

/// A repository whose files a pass reads: `id` is `None` for items without
/// one, `queued` when a queued item needs its pipeline catalog.
struct Wanted {
    id: Option<RepoId>,
    repo: Option<Repo>,
    queued: bool,
}

/// Repository configs and pipeline catalogs, read once per pass and at most
/// once per repository. Only the repositories of queued items need their
/// catalog; those of running items need their config.
#[derive(Default)]
pub(super) struct Envs {
    /// `None` records a repository whose config could not be read.
    configs: BTreeMap<RepoId, Option<RepoEnv>>,
    /// By repository (`None`: no repository); `None` when it did not load.
    catalogs: BTreeMap<Option<RepoId>, Option<Catalog>>,
}

impl Envs {
    /// Read the files of every repository with a queued or running item,
    /// before the run table is taken and off the async workers, so file
    /// I/O never holds up settles, spawns or `status`.
    pub(super) async fn prefetch(ctx: &DaemonContext, on: ReadOn) -> Result<Self, ArchonError> {
        let wanted = {
            let store = ctx.read_on(on).await?;
            let queued = store.item_repos("queued")?;
            let running = store.item_repos("running")?;
            let mut wanted = Vec::with_capacity(queued.len() + running.len());
            for (ids, queued) in [(queued, true), (running, false)] {
                for id in ids {
                    let repo = id.as_ref().map(|id| store.repo(&resolve::repo_ref(id)));
                    let repo = repo.transpose()?;
                    wanted.push(Wanted { id, repo, queued });
                }
            }
            wanted
        };
        tokio::task::spawn_blocking(move || {
            let mut envs = Self::default();
            for want in wanted {
                envs.read(want, RepoEnv::catalog);
            }
            envs
        })
        .await
        .map_err(|e| ArchonError::io("repository config task", std::io::Error::other(e)))
    }

    /// Read what `want` needs and is not read yet.
    fn read(&mut self, want: Wanted, discover: Discover) {
        assert_eq!(
            want.id.as_ref(),
            want.repo.as_ref().map(|r| &r.id),
            "a wanted repository is the one its id names"
        );
        let have_config = want
            .id
            .as_ref()
            .is_none_or(|id| self.configs.contains_key(id));
        let have_catalog = !want.queued || self.catalogs.contains_key(&want.id);
        if have_config && have_catalog {
            return;
        }
        let env = match RepoEnv::new(want.repo) {
            Ok(env) => Some(env),
            Err(error) => {
                tracing::warn!(repo = ?want.id, %error, "repository config unreadable; global caps apply");
                None
            }
        };
        if !have_catalog {
            let catalog = env.as_ref().and_then(|env| match discover(env) {
                Ok(catalog) => Some(catalog),
                Err(error) => {
                    tracing::debug!(repo = ?want.id, %error, "pipelines do not load; admitting one agent per item");
                    None
                }
            });
            self.catalogs.insert(want.id.clone(), catalog);
        }
        if let Some(id) = want.id {
            self.configs.entry(id).or_insert(env);
        }
    }

    /// A repository that gained a queued or running item since `prefetch`
    /// is read now, under the run table: rare, and still once per pass.
    async fn read_late(
        &mut self,
        ctx: &DaemonContext,
        on: ReadOn,
        id: Option<&RepoId>,
        queued: bool,
    ) -> Result<(), ArchonError> {
        let have_config = id.is_none_or(|id| self.configs.contains_key(id));
        let have_catalog = !queued || self.catalogs.contains_key(&id.cloned());
        if have_config && have_catalog {
            return Ok(());
        }
        let repo = match id {
            Some(id) => Some(ctx.read_on(on).await?.repo(&resolve::repo_ref(id))?),
            None => None,
        };
        let id = id.cloned();
        self.read(Wanted { id, repo, queued }, RepoEnv::catalog);
        Ok(())
    }

    fn base_spec(&self, item: &QueueItem) -> Option<&PipelineSpec> {
        self.catalogs
            .get(&item.repo)?
            .as_ref()?
            .get(&item.pipeline)
            .ok()
    }

    /// The pipeline the item would run, including its steered stages.
    fn shaped_spec(
        &self,
        store: &archon_queue::Store,
        item: &QueueItem,
    ) -> Result<Option<PipelineSpec>, ArchonError> {
        let Some(base) = self.base_spec(item) else {
            return Ok(None);
        };
        let Ok(spec) = crate::knobs::augment_item(base, item) else {
            return Ok(None);
        };
        match crate::executor::steer::shaped_in(store, item, spec) {
            Ok(spec) => Ok(Some(spec)),
            Err(error) if error.is_store() => Err(error),
            Err(_) => Ok(None),
        }
    }

    /// The first stage's fan-out and whether it is a team, admitted whole;
    /// one agent when the pipeline does not load (the start then fails the
    /// item with the reason).
    fn first_stage(&self, item: &QueuedCandidate) -> (u32, bool) {
        let catalog = self.catalogs.get(&item.repo);
        assert!(catalog.is_some(), "a queued item's catalog is read first");
        let Some(Some(catalog)) = catalog else {
            return (1, false);
        };
        match catalog.get(&item.pipeline) {
            Ok(spec) => spec.file.stages.first().map_or((1, false), |stage| {
                (stage.fan_out.max(1), stage.kind == StageKind::Team)
            }),
            Err(error) => {
                tracing::debug!(item = %item.item, %error, "pipeline does not load; admitting one agent");
                (1, false)
            }
        }
    }

    /// Whether provider weights route any item this pass reads, so its
    /// routing wants a quota reading.
    pub(super) fn weighted(&self, config: &Config) -> bool {
        let none = Default::default();
        config.models.provider_weights(&none).is_some()
            || (self.configs.values().flatten()).any(|env| env.provider_weights(config).is_some())
    }

    /// `max_per_repo` from each repository's config (0 = no override).
    fn repo_caps(&self) -> BTreeMap<RepoId, u32> {
        self.configs
            .iter()
            .map(|(id, env)| {
                let cap = env.as_ref().and_then(|e| e.config.limits.max_per_repo);
                (id.clone(), cap.unwrap_or(0))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use archon_core::id::QueueItemId;
    use archon_core::queue::Priority;
    use archon_core::repo::ShipMode;
    use archon_queue::dispatch::DependencyState;

    use super::*;

    static DISCOVERED: AtomicUsize = AtomicUsize::new(0);

    fn counting_discover(_: &RepoEnv) -> Result<Catalog, ArchonError> {
        DISCOVERED.fetch_add(1, Ordering::SeqCst);
        Ok(Catalog::builtin())
    }

    fn repo(dir: &Path, name: &str, config: &str) -> Repo {
        std::fs::create_dir_all(dir.join(".archon")).unwrap();
        std::fs::write(dir.join(".archon/config.toml"), config).unwrap();
        Repo {
            id: RepoId::new(),
            name: name.to_owned(),
            path: dir.to_owned(),
            ship: ShipMode::Local,
            base_branch: None,
            default_pipeline: None,
            autonomy_max: Default::default(),
            grant_merge: false,
            merge_waive_checks: Vec::new(),
            attribution: Default::default(),
            gh_user: None,
            tiers: Default::default(),
            confirmed_fast_check: None,
            confirmed_full_check: None,
            confirmed_release_check: None,
            added_at: archon_core::now(),
        }
    }

    fn wanted(repo: Option<&Repo>, queued: bool) -> Wanted {
        let id = repo.map(|r| r.id.clone());
        Wanted {
            id,
            repo: repo.cloned(),
            queued,
        }
    }

    fn candidate(repo: Option<&Repo>, pipeline: &str, seq: u64) -> QueuedCandidate {
        QueuedCandidate {
            item: QueueItemId::new(),
            repo: repo.map(|r| r.id.clone()),
            pipeline: pipeline.to_owned(),
            priority: Priority::Normal,
            created_seq: seq,
            deps: DependencyState::AllSucceeded,
            first_stage_agents: 0,
            gang: false,
            quota_hold: None,
            model_hold: None,
        }
    }

    #[test]
    fn a_pass_discovers_each_queued_repository_catalog_once() {
        let dir = tempfile::tempdir().unwrap();
        let queued = repo(&dir.path().join("a"), "a", "[limits]\nmax_per_repo = 2\n");
        let running = repo(&dir.path().join("b"), "b", "");
        let broken = repo(&dir.path().join("c"), "c", "not toml [");
        let mut envs = Envs::default();
        for want in [
            wanted(Some(&queued), true),
            wanted(None, true),
            wanted(Some(&running), false),
            wanted(Some(&broken), false),
            wanted(Some(&queued), true),
            wanted(Some(&running), false),
        ] {
            envs.read(want, counting_discover);
        }
        assert_eq!(
            DISCOVERED.load(Ordering::SeqCst),
            2,
            "repository a and no repository"
        );

        let spec = Catalog::builtin().get("refactor").unwrap().clone();
        let fan_out = spec.file.stages[0].fan_out.max(1);
        for seq in 0..20 {
            let repo = (seq % 2 == 0).then_some(&queued);
            assert_eq!(
                envs.first_stage(&candidate(repo, "refactor", seq)),
                (fan_out, false)
            );
            assert_eq!(
                envs.first_stage(&candidate(repo, "no-such-pipeline", seq)),
                (1, false)
            );
        }
        assert_eq!(
            DISCOVERED.load(Ordering::SeqCst),
            2,
            "candidates reuse the pass's catalogs"
        );
        let caps = envs.repo_caps();
        assert_eq!(caps.len(), 3);
        assert_eq!(caps[&queued.id], 2);
        assert_eq!(caps[&running.id], 0);
        assert_eq!(
            caps[&broken.id], 0,
            "an unreadable config leaves the global caps"
        );
    }
}
