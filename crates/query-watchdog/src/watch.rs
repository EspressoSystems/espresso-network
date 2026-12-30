use std::{collections::BTreeSet, convert::Infallible, ops::Range, sync::Arc, time::Duration};

use anyhow::bail;
use chrono::{DateTime, TimeDelta, Utc};
use clap::Args;
use serde::Deserialize;
use tokio::{sync::watch, time::Instant};

use crate::{
    block_time::{
        BLOCK_TIME_POLL_INTERVAL, BlockTimesSender, Cert2Json, HEADER_POLL_BUDGET, HeaderJson,
        HeaderVersionJson, MAX_HEADERS_PER_POLL, UnservedHeaders, header_route,
    },
    gaps::{Presence, find_gaps},
    kind::{Epochs, Height, HotshotEpochs, PointKind, Probe, RangeKind, next_chunk, probes},
    metrics::WatchdogMetrics,
    missing::MissingUpdate,
    node::{FetchError, FetchTarget, WatchedNode},
    outcome::{NotServed, Observation, ProbeResult, RangeFindings, RequestFailure, RequestHealth},
    report::{GAUGE_INTERVAL, ReportedNode, TICKS_PER_SUMMARY},
    retry::{ChunkQueue, REPRESENTATIVE_INTERVAL, RETRY_BUDGET, RetryQueue},
    schedule::{
        EtaOrigin, Frontier, NodeProgress, RunningSweep, SweepGate, SweepSchedule, SweepState,
        SweepWindow,
    },
    store::{NodeStore, PersistedMissingSet, Store},
    system::{Clock, System},
    view::{NodeView, NodeViewSlot, PAGE_ROWS, SweepEta, Tips, ViewSender, WatchCounters},
};

/// Pacing shared by all node watches.
#[derive(Clone, Debug, Args)]
pub struct WatchOptions {
    /// Time from one sweep start to the next; at most 1 year.
    #[arg(
        long,
        env = "ESPRESSO_QUERY_WATCHDOG_SWEEP_INTERVAL",
        value_parser = parse_year_bounded_duration,
        default_value = "1week"
    )]
    pub sweep_interval: Duration,
    /// Sweep once, then only follow the tip; `--sweep-interval` is ignored. A node that has not
    /// swept yet sweeps at once, and a restart does not sweep again. Removing the flag schedules
    /// the next sweep one interval after the last started.
    #[arg(long, env = "ESPRESSO_QUERY_WATCHDOG_SWEEP_ONCE")]
    pub sweep_once: bool,
    /// Wait before each request of one node watch.
    #[arg(
        long,
        env = "ESPRESSO_QUERY_WATCHDOG_REQUEST_INTERVAL",
        value_parser = humantime::parse_duration,
        default_value = "200ms"
    )]
    pub request_interval: Duration,
    /// Heights below the tip each sweep checks; absent means the whole chain.
    #[arg(
        long,
        env = "ESPRESSO_QUERY_WATCHDOG_RETENTION_BLOCKS",
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    pub retention_blocks: Option<u64>,
}

impl WatchOptions {
    /// `Archive` when `retention_blocks` is absent.
    pub fn sweep_window(&self) -> SweepWindow {
        self.retention_blocks
            .map_or(SweepWindow::Archive, |blocks| SweepWindow::Retention {
                blocks,
            })
    }

    /// `sweep_interval` as a chrono delta; at most a year, checked when the option is parsed.
    pub fn sweep_interval_delta(&self) -> TimeDelta {
        TimeDelta::from_std(self.sweep_interval).expect("sweep_interval is checked at parse time")
    }

    /// `Once` with `--sweep-once`, else `Every(sweep_interval)`.
    pub fn sweep_schedule(&self) -> SweepSchedule {
        if self.sweep_once {
            SweepSchedule::Once
        } else {
            SweepSchedule::Every(self.sweep_interval_delta())
        }
    }
}

/// The longest `--sweep-interval`: one year (humantime's `year`).
/// Bounded, so adding either to a time cannot overflow.
const MAX_OPTION_DURATION: Duration = Duration::from_secs(31_557_600);

/// Parses a humantime duration of at most `MAX_OPTION_DURATION`.
fn parse_year_bounded_duration(text: &str) -> Result<Duration, String> {
    let duration = humantime::parse_duration(text).map_err(|error| error.to_string())?;
    if duration > MAX_OPTION_DURATION {
        return Err(format!("{text} is longer than 1 year"));
    }
    Ok(duration)
}

/// The part of `v1/config/hotshot` the watchdog reads.
#[derive(Deserialize)]
struct NetworkConfig {
    config: HotshotEpochs,
}

/// Time between tip polls and between polls of a node's merklized state height.
const TIP_POLL_INTERVAL: Duration = Duration::from_secs(10);

/// Parts shared by all node watches; every field is a cheap clone.
#[derive(Clone)]
pub struct Watchdog<C: Clock> {
    system: System<C>,
    options: WatchOptions,
    metrics: Arc<WatchdogMetrics>,
    store: Store,
}

impl<C: Clock> Watchdog<C> {
    /// Holds the parts.
    pub fn new(
        system: System<C>,
        options: WatchOptions,
        metrics: Arc<WatchdogMetrics>,
        store: Store,
    ) -> Self {
        Self {
            system,
            options,
            metrics,
            store,
        }
    }

    /// Loads the missing set and the stored progress and publishes the first view; the reporter
    /// owns the gauges. When the node has answered, the watch begins at once (progress created or
    /// clamped, `watching` or `resumed` logged); otherwise `run` begins it at the first answer.
    pub async fn start_node(
        &self,
        node: WatchedNode,
        tips: watch::Receiver<Tips>,
        epochs: Epochs,
        view: ViewSender,
    ) -> anyhow::Result<NodeWatch<C>> {
        let frontier = Frontier::new(Height(0), self.options.sweep_window());
        let store = self.store.node(&node.label);
        let stored = store.load_progress().await?;
        let missing = PersistedMissingSet::load(store.clone(), epochs).await?;
        let mut watch = NodeWatch {
            watchdog: self.clone(),
            node,
            tips,
            frontier,
            missing,
            store,
            progress: stored.unwrap_or_else(|| NodeProgress::first_run(&frontier)),
            startup: Startup::WaitingForHeight { stored },
            gate: SweepGate::Open,
            merklized_state_height: None,
            next_state_poll_at: self.system.clock.instant(),
            next_representative_at: self.system.clock.instant(),
            counters: WatchCounters::default(),
            trimmed_to: Height(0),
            recovery: ChunkQueue::default(),
            eta_origin: None,
            view,
        };
        watch.begin_if_height_known().await?;
        watch.publish();
        Ok(watch)
    }

    /// First heights, errors when no node answers; returns the poller and the receiver every
    /// `NodeWatch` and the reporter read.
    pub async fn start_tip_poller(
        &self,
        nodes: Vec<WatchedNode>,
    ) -> anyhow::Result<(TipPoller<C>, watch::Receiver<Tips>)> {
        let mut tips = Tips::default();
        if self.fetch_tips(&nodes, &mut tips).await == 0 {
            let labels: Vec<_> = nodes.iter().map(|node| &node.label).collect();
            bail!("no watched node answered v1/node/block-height: {labels:?}");
        }
        self.metrics.set_tip_height(tips.max())?;
        let (sender, receiver) = watch::channel(tips.clone());
        let poller = TipPoller {
            watchdog: self.clone(),
            nodes,
            tips,
            sender,
        };
        Ok((poller, receiver))
    }

    /// The reporter over `nodes`, reading the live node heights.
    pub fn start_reporter(
        &self,
        tips: watch::Receiver<Tips>,
        nodes: Vec<NodeViewSlot>,
    ) -> Reporter<C> {
        Reporter {
            watchdog: self.clone(),
            tips,
            nodes: nodes.into_iter().map(ReportedNode::new).collect(),
        }
    }

    /// The block time poller over `nodes`' views, publishing into `sender`.
    pub fn start_block_time_poller(
        &self,
        nodes: Vec<NodeViewSlot>,
        sender: BlockTimesSender,
    ) -> BlockTimePoller<C> {
        BlockTimePoller {
            watchdog: self.clone(),
            nodes,
            unserved: UnservedHeaders::default(),
            sender,
        }
    }

    /// Deletes the stored state (`--reset`) and always logs a WARN.
    pub async fn reset_state(&self) -> anyhow::Result<()> {
        let deleted = self.store.reset().await?;
        tracing::warn!(deleted, "--reset deleted the stored state");
        Ok(())
    }

    /// `v1/config/hotshot` from the first node that answers, through `From<HotshotEpochs> for
    /// Epochs`.
    pub async fn fetch_epochs(&self, nodes: &[WatchedNode]) -> anyhow::Result<Epochs> {
        let mut failures = Vec::new();
        for node in nodes {
            match self
                .system
                .http
                .get_json::<NetworkConfig>(node, "v1/config/hotshot")
                .await
            {
                Ok(NetworkConfig { config }) => return Ok(config.into()),
                Err(error) => {
                    self.metrics
                        .count_fetch_error(&node.label, FetchTarget::Config, &error);
                    failures.push(format!("{}: {error}", node.label));
                },
            }
        }
        bail!(
            "no watched node serves v1/config/hotshot: {}",
            failures.join("; ")
        )
    }

    /// Records the `v1/node/block-height` of every node in `tips`; returns how many answered.
    async fn fetch_tips(&self, nodes: &[WatchedNode], tips: &mut Tips) -> usize {
        let mut answered = 0;
        for node in nodes {
            match self
                .system
                .http
                .get_json::<u64>(node, "v1/node/block-height")
                .await
            {
                Ok(height) => {
                    tips.observed(&node.label, Height(height));
                    answered += 1;
                },
                Err(error) => {
                    tracing::debug!(node = %node.label, %error, "tip request failed");
                    self.metrics
                        .count_fetch_error(&node.label, FetchTarget::BlockHeight, &error);
                },
            }
        }
        answered
    }
}

/// Publishes the block height of every watched node and their maximum every `TIP_POLL_INTERVAL`.
pub struct TipPoller<C: Clock> {
    watchdog: Watchdog<C>,
    nodes: Vec<WatchedNode>,
    tips: Tips,
    sender: watch::Sender<Tips>,
}

impl<C: Clock> TipPoller<C> {
    /// Polls forever, returning only an error; a node that does not answer keeps its height.
    pub async fn run(mut self) -> anyhow::Result<Infallible> {
        loop {
            self.watchdog.system.clock.sleep(TIP_POLL_INTERVAL).await;
            self.watchdog.fetch_tips(&self.nodes, &mut self.tips).await;
            self.watchdog.metrics.set_tip_height(self.tips.max())?;
            self.sender.send_replace(self.tips.clone());
        }
    }
}

/// Fetches the first block time of every listed missing row without one, every `BLOCK_TIME_POLL_INTERVAL`.
pub struct BlockTimePoller<C: Clock> {
    watchdog: Watchdog<C>,
    nodes: Vec<NodeViewSlot>,
    unserved: UnservedHeaders,
    sender: BlockTimesSender,
}

impl<C: Clock> BlockTimePoller<C> {
    /// `poll_once`, sleep `BLOCK_TIME_POLL_INTERVAL`, forever.
    pub async fn run(mut self) -> Infallible {
        loop {
            self.poll_once().await;
            self.watchdog
                .system
                .clock
                .sleep(BLOCK_TIME_POLL_INTERVAL)
                .await;
        }
    }

    /// Missing row blocks of every published view; `retain_shown` on times and `unserved`; each
    /// `to_fetch` height that some node has reached, at most `MAX_HEADERS_PER_POLL` and until
    /// `HEADER_POLL_BUDGET` has passed, through `fetch_block_time`, publishing each time or
    /// recording it unserved.
    async fn poll_once(&mut self) {
        let shown: BTreeSet<Height> = self
            .nodes
            .iter()
            .flat_map(|slot| {
                slot.view
                    .borrow()
                    .as_ref()
                    .map(NodeView::missing_row_blocks)
                    .unwrap_or_default()
            })
            .collect();
        self.unserved.retain_shown(&shown);
        self.sender
            .send_if_modified(|times| times.retain_shown(&shown));
        let to_fetch = {
            let times = self.sender.borrow();
            let now = self.watchdog.system.clock.now();
            self.unserved.to_fetch(&shown, &times, now)
        };
        let deadline = self.watchdog.system.clock.instant() + HEADER_POLL_BUDGET;
        let mut fetched = 0;
        for height in to_fetch {
            if self.watchdog.system.clock.instant() >= deadline {
                break;
            }
            let nodes = self.nodes_with_block(height);
            if nodes.is_empty() {
                continue;
            }
            match self.fetch_block_time(height, nodes).await {
                Some(time) => self.sender.send_modify(|times| times.insert(height, time)),
                None => {
                    let now = self.watchdog.system.clock.now();
                    self.unserved.record(height, now);
                },
            }
            fetched += 1;
            if fetched == MAX_HEADERS_PER_POLL {
                break;
            }
        }
    }

    /// Nodes in `--nodes` order whose published `newest_block()` reaches `height`.
    fn nodes_with_block(&self, height: Height) -> Vec<WatchedNode> {
        self.nodes
            .iter()
            .filter(|slot| {
                let view = slot.view.borrow();
                view.as_ref()
                    .and_then(NodeView::newest_block)
                    .is_some_and(|newest| newest >= height)
            })
            .map(|slot| slot.node.clone())
            .collect()
    }

    /// The header time of `height` from the first of `nodes` that serves a decodable header, each
    /// request after `request_interval`; failures are logged at DEBUG and not counted.
    async fn fetch_block_time(
        &self,
        height: Height,
        nodes: Vec<WatchedNode>,
    ) -> Option<DateTime<Utc>> {
        let system = &self.watchdog.system;
        for node in nodes {
            system
                .clock
                .sleep(self.watchdog.options.request_interval)
                .await;
            match system
                .http
                .get_json::<HeaderJson>(&node, &header_route(height))
                .await
            {
                Ok(header) => match header.block_time() {
                    Some(time) => return Some(time),
                    None => {
                        tracing::debug!(node = %node.label, height = height.0, "header timestamp out of range")
                    },
                },
                Err(error) => {
                    tracing::debug!(node = %node.label, height = height.0, %error, "header request failed");
                },
            }
        }
        None
    }
}

/// Writes gauges every `GAUGE_INTERVAL` and logs every `TICKS_PER_SUMMARY` ticks for every node,
/// from published views only.
pub struct Reporter<C: Clock> {
    watchdog: Watchdog<C>,
    tips: watch::Receiver<Tips>,
    nodes: Vec<ReportedNode>,
}

impl<C: Clock> Reporter<C> {
    /// `tick(0)`, then forever: sleep `GAUGE_INTERVAL`, `tick(tick_index + 1)`. Returns only an
    /// error.
    pub async fn run(mut self) -> anyhow::Result<Infallible> {
        let mut tick_index = 0;
        loop {
            self.tick(tick_index)?;
            self.watchdog.system.clock.sleep(GAUGE_INTERVAL).await;
            tick_index += 1;
        }
    }

    /// `ReportedNode::report` and `export_node` for every node at `clock.now()`, then
    /// `set_not_found_units` with the sum of `not_found_units` over the reports; also
    /// `ReportedNode::log` when `tick_index` is a positive multiple of `TICKS_PER_SUMMARY`.
    fn tick(&mut self, tick_index: u64) -> anyhow::Result<()> {
        let now = self.watchdog.system.clock.now();
        let tips = self.tips.borrow().clone();
        let log = tick_index > 0 && tick_index.is_multiple_of(TICKS_PER_SUMMARY);
        let mut not_found_units = 0;
        for node in &mut self.nodes {
            let report = node.report(&tips, now)?;
            not_found_units += report.summary.not_found_units;
            self.watchdog.metrics.export_node(&report)?;
            if log {
                node.log(&report);
            }
        }
        self.watchdog.metrics.set_not_found_units(not_found_units)?;
        Ok(())
    }
}

/// First run or resume of a node watch, for the start line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeStart {
    Fresh,
    Resumed,
}

/// Requests one chunk sent and their combined health.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChunkChecked {
    pub sent: usize,
    pub health: RequestHealth,
}

/// Whether the watch has built its progress from the node's own height.
#[derive(Clone, Copy, Debug)]
enum Startup {
    /// The node has not answered; `stored` is the progress of an earlier run.
    WaitingForHeight {
        stored: Option<NodeProgress>,
    },
    Begun,
}

/// Checker of one watched node: follow, retries and sweep, one request at a time.
pub struct NodeWatch<C: Clock> {
    watchdog: Watchdog<C>,
    node: WatchedNode,
    tips: watch::Receiver<Tips>,
    /// Set once per loop iteration from the node's own height in `tips`.
    frontier: Frontier,
    missing: PersistedMissingSet,
    store: NodeStore,
    progress: NodeProgress,
    startup: Startup,
    gate: SweepGate,
    merklized_state_height: Option<Height>,
    next_state_poll_at: Instant,
    /// Earliest time of the next representative probe, `REPRESENTATIVE_INTERVAL` after the last.
    next_representative_at: Instant,
    counters: WatchCounters,
    /// Window start of the last `ForgetBelow`; `Height(0)` at start.
    trimmed_to: Height,
    /// Confirmed rows still to re-check after the representative was found present; empty at
    /// start.
    recovery: ChunkQueue,
    eta_origin: Option<EtaOrigin>,
    view: ViewSender,
}

impl<C: Clock> NodeWatch<C> {
    fn clock(&self) -> &C {
        &self.watchdog.system.clock
    }

    /// Runs the loop until a store error: frontier, `trim_step`, state poll, follow, retry and
    /// sweep steps; idles when nothing was sent.
    pub async fn run(mut self) -> anyhow::Result<()> {
        self.await_own_height().await?;
        loop {
            let own = self.tips.borrow_and_update().node(&self.node.label);
            let own = own.expect("the node answered before the loop starts");
            self.frontier = Frontier::new(own, self.watchdog.options.sweep_window());
            self.trim_step().await?;
            self.poll_state_height().await;
            let mut sent = self.follow_step().await?;
            sent += self.retry_step().await?;
            sent += self.sweep_step().await?;
            if sent == 0 {
                let wait = self
                    .next_state_poll_at
                    .saturating_duration_since(self.clock().instant());
                tokio::select! {
                    () = self.watchdog.system.clock.sleep(wait) => {},
                    changed = self.tips.changed() => changed?,
                }
            }
        }
    }

    /// Waits for the node's first block height, then `begin_if_height_known`.
    async fn await_own_height(&mut self) -> anyhow::Result<()> {
        loop {
            self.begin_if_height_known().await?;
            if matches!(self.startup, Startup::Begun) {
                return Ok(());
            }
            self.tips.changed().await?;
        }
    }

    /// Once the node's own height is known: builds the frontier, creates the progress or clamps
    /// the stored one to the window, drops persisted rows above `settled_end`, logs `watching` or
    /// `resumed`.
    async fn begin_if_height_known(&mut self) -> anyhow::Result<()> {
        let Startup::WaitingForHeight { stored } = self.startup else {
            return Ok(());
        };
        let Some(own) = self.tips.borrow().node(&self.node.label) else {
            return Ok(());
        };
        self.startup = Startup::Begun;
        self.frontier = Frontier::new(own, self.watchdog.options.sweep_window());
        let start = match stored {
            Some(progress) => {
                self.progress = progress.clamped_to(self.frontier.window_start());
                NodeStart::Resumed
            },
            None => {
                self.progress = NodeProgress::first_run(&self.frontier);
                self.store.save_progress(&self.progress).await?;
                NodeStart::Fresh
            },
        };
        self.reset_eta_origin();
        self.drop_rows_above_height().await?;
        self.log_started(start);
        self.publish();
        Ok(())
    }

    /// Drops persisted rows the node cannot serve yet, so they never count with old ages.
    async fn drop_rows_above_height(&mut self) -> anyhow::Result<()> {
        let update = MissingUpdate::ForgetAbove(self.frontier.settled_end());
        let now = self.clock().now();
        let diff = self.missing.apply(update, now).await?;
        if diff.rows_removed > 0 {
            tracing::info!(
                node = %self.node.label,
                rows = diff.rows_removed,
                "dropped rows above the node's own height"
            );
        }
        Ok(())
    }

    /// The `watching` or `resumed` line.
    fn log_started(&self, start: NodeStart) {
        let node = &self.node.label;
        let tip_height = self.frontier.tip().0;
        let summary = self
            .snapshot()
            .summary(self.frontier.tip(), self.clock().now());
        if start == NodeStart::Fresh {
            tracing::info!(%node, tip_height, %summary, "watching");
            return;
        }
        let next_start = self
            .progress
            .sweep
            .next_start(self.watchdog.options.sweep_schedule());
        let (sweep, next_height, until_height, start_at) = match &self.progress.sweep {
            SweepState::Running { sweep, .. } => (
                "running",
                Some(sweep.next_height.0),
                Some(sweep.until_height.0),
                None,
            ),
            SweepState::NeverSwept | SweepState::Waiting { .. } => {
                ("waiting", None, None, next_start.map(|t| t.to_rfc3339()))
            },
            SweepState::Done { .. } => ("done", None, None, None),
        };
        tracing::info!(
            %node,
            follow_next_height = self.progress.follow_next_height.0,
            sweep,
            next_height,
            until_height,
            start_at,
            %summary,
            "resumed"
        );
    }

    /// Retention: when `frontier.window_start` is above `trimmed_to`, clamps progress, applies
    /// `ForgetBelow` and adds `rows_removed` to `counters.forgotten_rows`. Archive: `window_start`
    /// stays 0, never runs.
    async fn trim_step(&mut self) -> anyhow::Result<()> {
        let window_start = self.frontier.window_start();
        if window_start <= self.trimmed_to {
            return Ok(());
        }
        let clamped = self.progress.clamped_to(window_start);
        if clamped != self.progress {
            let sweep_changed = clamped.sweep != self.progress.sweep;
            self.commit_progress(clamped).await?;
            if sweep_changed {
                self.reset_eta_origin();
            }
        }
        let now = self.clock().now();
        let diff = self
            .missing
            .apply(MissingUpdate::ForgetBelow(window_start), now)
            .await?;
        self.counters.forgotten_rows += diff.rows_removed as u64;
        self.recovery
            .forget_below(window_start, self.missing.set().epochs());
        self.trimmed_to = window_start;
        self.publish();
        Ok(())
    }

    /// Refreshes the merklized state height when due.
    async fn poll_state_height(&mut self) {
        let now = self.clock().instant();
        if now < self.next_state_poll_at {
            return;
        }
        self.next_state_poll_at = now + TIP_POLL_INTERVAL;
        self.clock()
            .sleep(self.watchdog.options.request_interval)
            .await;
        match self
            .watchdog
            .system
            .http
            .get_json::<u64>(&self.node, "v1/block-state/block-height")
            .await
        {
            Ok(height) => {
                self.merklized_state_height = Some(Height(height));
                self.publish();
            },
            Err(error) => self.record_error(FetchTarget::MerklizedStateHeight, &error),
        }
    }

    /// Checks the next follow chunk, then `gate.after_follow_chunk`; returns requests sent.
    async fn follow_step(&mut self) -> anyhow::Result<usize> {
        let Some(chunk) = next_chunk(
            self.progress.follow_next_height,
            self.frontier.settled_end(),
        ) else {
            return Ok(0);
        };
        let checked = self.check_chunk(&chunk).await?;
        self.gate = self
            .gate
            .after_follow_chunk(checked.health, self.clock().instant());
        self.commit_progress(NodeProgress {
            follow_next_height: chunk.end,
            ..self.progress
        })
        .await?;
        self.publish();
        Ok(checked.sent)
    }

    /// `RetryQueue::new` at `now`; while `RETRY_BUDGET` from the step start has time left: `recovery`,
    /// the representative when `recovery` was empty at the step start (a result that `found_present`
    /// sets `recovery = ChunkQueue::confirmed(set)`), `recovery` again, due not-found rows, then due
    /// failed rows. Recovery and the representative go first so that not-found rows, due every
    /// minute, cannot use the whole budget; returns requests sent.
    async fn retry_step(&mut self) -> anyhow::Result<usize> {
        let deadline = self.clock().instant() + RETRY_BUDGET;
        let mut queue = RetryQueue::new(self.missing.set(), self.clock().now());
        let representative = queue
            .representative
            .take()
            .filter(|_| self.recovery.is_empty());
        let mut sent = self.drain_recovery(deadline).await?;
        sent += self.probe_representative(representative, deadline).await?;
        sent += self.drain_recovery(deadline).await?;
        sent += self.drain(&mut queue.not_found, deadline).await?;
        sent += self.drain(&mut queue.failed, deadline).await?;
        if sent > 0 {
            self.publish();
        }
        Ok(sent)
    }

    /// Probes `queue` until it is empty or `deadline`; returns requests sent.
    async fn drain(&mut self, queue: &mut ChunkQueue, deadline: Instant) -> anyhow::Result<usize> {
        let mut sent = 0;
        while self.clock().instant() < deadline
            && let Some(probe) = queue.next_probe()
        {
            self.check_probe(&probe).await?;
            sent += 1;
        }
        Ok(sent)
    }

    /// `drain` of `recovery`.
    async fn drain_recovery(&mut self, deadline: Instant) -> anyhow::Result<usize> {
        let mut recovery = std::mem::take(&mut self.recovery);
        let sent = self.drain(&mut recovery, deadline).await;
        self.recovery = recovery;
        sent
    }

    /// Probes the representative before `deadline`, at most once per `REPRESENTATIVE_INTERVAL`; a present result queues every confirmed row
    /// in `recovery`. Returns requests sent.
    async fn probe_representative(
        &mut self,
        representative: Option<Probe>,
        deadline: Instant,
    ) -> anyhow::Result<usize> {
        let now = self.clock().instant();
        let Some(probe) =
            representative.filter(|_| now < deadline && now >= self.next_representative_at)
        else {
            return Ok(0);
        };
        let result = self.check_probe(&probe).await?;
        self.next_representative_at = self.clock().instant() + REPRESENTATIVE_INTERVAL;
        if result.found_present() {
            self.recovery = ChunkQueue::confirmed(self.missing.set());
        }
        Ok(1)
    }

    /// Reschedules, starts or finishes the sweep without the gate; sends the next chunk only when
    /// `gate.admits`, then `gate.after_sweep_chunk`; returns requests sent.
    async fn sweep_step(&mut self) -> anyhow::Result<usize> {
        let before = self.progress;
        let sent = self.advance_sweep().await?;
        if sent > 0 || self.progress != before {
            self.publish();
        }
        Ok(sent)
    }

    /// The work of `sweep_step` without the publish.
    async fn advance_sweep(&mut self) -> anyhow::Result<usize> {
        let schedule = self.watchdog.options.sweep_schedule();
        let rescheduled = self.progress.sweep.rescheduled(schedule);
        if rescheduled != self.progress.sweep {
            self.commit_progress(NodeProgress {
                sweep: rescheduled,
                ..self.progress
            })
            .await?;
        }
        if matches!(
            self.progress.sweep,
            SweepState::NeverSwept | SweepState::Waiting { .. }
        ) {
            if !self.progress.sweep.is_due(schedule, self.clock().now()) {
                return Ok(0);
            }
            self.start_sweep().await?;
        }
        let SweepState::Running {
            sweep,
            last_completed_at,
        } = self.progress.sweep
        else {
            return Ok(0);
        };
        let Some(chunk) = sweep.next_chunk() else {
            self.finish_sweep(sweep).await?;
            return Ok(0);
        };
        if chunk.end > self.frontier.settled_end() {
            return Ok(0);
        }
        if !self.gate.admits(self.clock().instant()) {
            return Ok(0);
        }
        let checked = self.check_chunk(&chunk).await?;
        self.gate = self
            .gate
            .after_sweep_chunk(checked.health, self.clock().instant());
        self.commit_progress(NodeProgress {
            sweep: SweepState::Running {
                sweep: sweep.advanced(chunk.end),
                last_completed_at,
            },
            ..self.progress
        })
        .await?;
        Ok(checked.sent)
    }

    /// Starts a sweep over `frontier.sweep_range()` and logs `sweep started`.
    async fn start_sweep(&mut self) -> anyhow::Result<()> {
        let range = self.frontier.sweep_range();
        let sweep = self
            .progress
            .sweep
            .started(range.clone(), self.clock().now());
        self.commit_progress(NodeProgress {
            sweep,
            ..self.progress
        })
        .await?;
        self.reset_eta_origin();
        tracing::info!(
            node = %self.node.label,
            start_height = range.start.0,
            until_height = range.end.0,
            "sweep started"
        );
        Ok(())
    }

    /// Finishes `sweep` and logs `sweep completed` (WARN on a backward clock step).
    async fn finish_sweep(&mut self, sweep: RunningSweep) -> anyhow::Result<()> {
        let completed_at = self.clock().now();
        let duration = (completed_at - sweep.started_at)
            .to_std()
            .unwrap_or_else(|_| {
                tracing::warn!(
                    node = %self.node.label,
                    started_at = %sweep.started_at,
                    %completed_at,
                    "sweep completed before it started, the clock stepped back"
                );
                Duration::ZERO
            });
        let schedule = self.watchdog.options.sweep_schedule();
        self.commit_progress(NodeProgress {
            sweep: sweep.finished(schedule, completed_at),
            ..self.progress
        })
        .await?;
        self.reset_eta_origin();
        let summary = self.snapshot().summary(self.frontier.tip(), completed_at);
        tracing::info!(
            node = %self.node.label,
            duration = %humantime::format_duration(duration),
            %summary,
            "sweep completed"
        );
        Ok(())
    }

    /// `check_probe` for every probe of the chunk.
    async fn check_chunk(&mut self, chunk: &Range<Height>) -> anyhow::Result<ChunkChecked> {
        let to_check = probes(chunk, self.missing.set().epochs());
        let mut health = RequestHealth::Answered;
        for probe in &to_check {
            health = health.and(self.check_probe(probe).await?.gate_health());
        }
        Ok(ChunkChecked {
            sent: to_check.len(),
            health,
        })
    }

    /// `observe`, `missing.apply`; returns the applied result. The steps publish.
    async fn check_probe(&mut self, probe: &Probe) -> anyhow::Result<ProbeResult> {
        let result = self.observe(probe).await;
        let now = self.clock().now();
        self.missing
            .apply(MissingUpdate::Observed(result.clone()), now)
            .await?;
        Ok(result)
    }

    /// Sends the probe and, for a range 404, runs `find_gaps` with `missing.set().known(..)`;
    /// counts errors.
    async fn observe(&mut self, probe: &Probe) -> ProbeResult {
        let answer = self.send_probe(probe).await;
        let observation = match &answer {
            Ok(()) => Observation::Present,
            Err(error) => {
                self.record_error(FetchTarget::Data(probe.kind()), error);
                error.not_served().into()
            },
        };
        match probe {
            Probe::Range { kind, heights } => {
                let findings = match observation {
                    Observation::NotFound => {
                        let known = self.missing.set().known(*kind, heights);
                        let mut prober = RangeProber {
                            watch: self,
                            kind: *kind,
                        };
                        find_gaps(&mut prober, heights.clone(), known).await
                    },
                    Observation::Present | Observation::Failed(_) => {
                        RangeFindings::uniform(heights.clone(), observation)
                    },
                };
                ProbeResult::Range {
                    kind: *kind,
                    findings,
                }
            },
            Probe::Point { kind, height } => ProbeResult::Point {
                kind: *kind,
                height: *height,
                observation,
            },
            Probe::Epoch { kind, epoch } => ProbeResult::Epoch {
                kind: *kind,
                epoch: *epoch,
                observation,
            },
        }
    }

    /// `send_head`; a 404 of a probe with a peer fetch route goes on to `send_peer_fetch`. A
    /// boundary cert2 is read instead, by `fetch_boundary_cert2`.
    async fn send_probe(&mut self, probe: &Probe) -> Result<(), FetchError> {
        if let Probe::Point {
            kind: PointKind::BoundaryCert2,
            height,
        } = probe
        {
            return self.fetch_boundary_cert2(probe, *height).await;
        }
        let answer = self.send_head(probe).await;
        match (&answer, probe.peer_fetch_route()) {
            (Err(FetchError::NotFound), Some(route)) => self.send_peer_fetch(probe, &route).await,
            _ => answer,
        }
    }

    /// Reads the cert2 at `height`. One without its signatures proves nothing and counts as a 404,
    /// although the node answers 200; a real 404 goes on to `confirm_missing_cert2`.
    async fn fetch_boundary_cert2(
        &mut self,
        probe: &Probe,
        height: Height,
    ) -> Result<(), FetchError> {
        self.pace(probe).await;
        let http = &self.watchdog.system.http;
        match http.get_json::<Cert2Json>(&self.node, &probe.route()).await {
            Ok(cert2) if cert2.has_signatures() => Ok(()),
            Ok(_) => {
                tracing::debug!(node = %self.node.label, %height, "boundary cert2 lacks its signatures");
                Err(FetchError::NotFound)
            },
            Err(FetchError::NotFound) => self.confirm_missing_cert2(probe, height).await,
            Err(error) => Err(error),
        }
    }

    /// After a 404 for the cert2 at `height`: `Ok` when the block is from before cert2s existed, so
    /// nothing is missing, else the 404. A failure to read the header is reported as it is.
    async fn confirm_missing_cert2(
        &mut self,
        probe: &Probe,
        height: Height,
    ) -> Result<(), FetchError> {
        self.pace(probe).await;
        let http = &self.watchdog.system.http;
        let header: HeaderVersionJson = http.get_json(&self.node, &header_route(height)).await?;
        if header.has_cert2() {
            Err(FetchError::NotFound)
        } else {
            Ok(())
        }
    }

    /// Waits `request_interval`, counts the probe, sends HEAD.
    async fn send_head(&mut self, probe: &Probe) -> Result<(), FetchError> {
        self.pace(probe).await;
        self.watchdog.system.http.head(&self.node, probe).await
    }

    /// A healing attempt after the node's own route answered 404: a 200 from `route` means the
    /// node fetched and stored the object (`Ok`, a local miss). Any other result keeps the 404,
    /// since a node that cannot serve the object through its peers cannot serve clients either;
    /// the cause goes to the DEBUG log.
    async fn send_peer_fetch(&mut self, probe: &Probe, route: &str) -> Result<(), FetchError> {
        self.pace(probe).await;
        match self
            .watchdog
            .system
            .http
            .head_peer_fetch(&self.node, route)
            .await
        {
            Ok(()) => {
                self.watchdog
                    .metrics
                    .count_local_miss(&self.node.label, probe.kind());
                Ok(())
            },
            Err(error) => {
                tracing::debug!(node = %self.node.label, route, %error, "no peer served the object");
                Err(FetchError::NotFound)
            },
        }
    }

    /// Waits `request_interval` and counts the probe.
    async fn pace(&mut self, probe: &Probe) {
        self.clock()
            .sleep(self.watchdog.options.request_interval)
            .await;
        self.watchdog
            .metrics
            .count_probe(&self.node.label, probe.kind());
    }

    /// Counts a failed request in metrics and `counters.errors`.
    fn record_error(&mut self, target: FetchTarget, error: &FetchError) {
        tracing::debug!(node = %self.node.label, target = target.label(), %error, "request failed");
        self.watchdog
            .metrics
            .count_fetch_error(&self.node.label, target, error);
        self.counters.errors.count(error.not_served());
    }

    /// Saves `progress` and makes it current; the only progress write.
    async fn commit_progress(&mut self, progress: NodeProgress) -> anyhow::Result<()> {
        self.store.save_progress(&progress).await?;
        self.progress = progress;
        Ok(())
    }

    /// The view of the current state at `clock.now()`.
    fn snapshot(&self) -> NodeView {
        let now = self.clock().now();
        let sweep_eta = self.sweep_eta().and_then(|remaining| {
            let finish = now.checked_add_signed(TimeDelta::from_std(remaining).ok()?)?;
            Some(SweepEta { remaining, finish })
        });
        let set = self.missing.set();
        NodeView {
            published_at: now,
            frontier: self.frontier,
            progress: self.progress,
            merklized_state_height: self.merklized_state_height,
            epochs: set.epochs(),
            not_found_units: set.not_found_units(self.tally_settled_end()),
            tallies: set.tallies(),
            listed: set.listed(PAGE_ROWS),
            counters: self.counters.clone(),
            next_sweep_start: self
                .progress
                .sweep
                .next_start(self.watchdog.options.sweep_schedule()),
            sweep_eta,
        }
    }

    /// The settled end of `not_found_units`. Until the node's own height is known, the
    /// stored follow height: what was settled before the restart still counts, so an unreachable
    /// node keeps its count.
    fn tally_settled_end(&self) -> Height {
        match self.startup {
            Startup::WaitingForHeight {
                stored: Some(progress),
            } => progress.follow_next_height,
            Startup::WaitingForHeight { stored: None } | Startup::Begun => {
                self.frontier.settled_end()
            },
        }
    }

    /// `send_replace(Some(snapshot()))`; never fails without receivers.
    fn publish(&self) {
        self.view.send_replace(Some(self.snapshot()));
    }

    /// ETA of the running sweep at the pace since `eta_origin`.
    fn sweep_eta(&self) -> Option<Duration> {
        let SweepState::Running { sweep, .. } = &self.progress.sweep else {
            return None;
        };
        self.eta_origin?.remaining(self.clock().instant(), sweep)
    }

    /// Restarts the ETA rate from now at the running sweep's next height; none otherwise.
    fn reset_eta_origin(&mut self) {
        self.eta_origin = match &self.progress.sweep {
            SweepState::Running { sweep, .. } => Some(EtaOrigin {
                at: self.clock().instant(),
                next_height: sweep.next_height,
            }),
            _ => None,
        };
    }
}

/// Asks one node which heights of one range kind it serves, for `find_gaps`.
struct RangeProber<'a, C: Clock> {
    watch: &'a mut NodeWatch<C>,
    kind: RangeKind,
}

impl<C: Clock> Presence for RangeProber<'_, C> {
    async fn all_present(&mut self, heights: Range<Height>) -> Result<bool, RequestFailure> {
        let probe = Probe::Range {
            kind: self.kind,
            heights,
        };
        match self.watch.send_probe(&probe).await {
            Ok(()) => Ok(true),
            Err(error) => match error.not_served() {
                NotServed::NotFound => Ok(false),
                NotServed::Failed(failure) => {
                    self.watch
                        .record_error(FetchTarget::Data(self.kind.into()), &error);
                    Err(failure)
                },
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        str::FromStr,
        sync::{
            Mutex,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
    };

    use axum::{
        Router,
        extract::State,
        http::{Method, StatusCode, Uri},
    };
    use chrono::{DateTime, Utc};
    use pretty_assertions::assert_eq;
    use prometheus::Registry;
    use sqlx::sqlite::SqliteConnectOptions;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    use tracing::Level;
    use url::Url;

    use super::*;
    use crate::{
        block_time::{BlockTimes, BlockTimesReceiver, HEADER_RETRY_INTERVAL, header_route},
        capture::Capture,
        http::Page,
        kind::{DataKind, Epoch, EpochKind},
        missing::RowKey,
        node::{NodeHttp, ProbeTimeouts},
        schedule::{CompletedSweep, RunningSweep},
        state::{RetryDelay, UnitState},
        system::ManualClock,
        view::{self, ViewReceiver},
    };

    const CONFIG_OFF: &str = r#"{"config":{"epoch_height":0,"epoch_start_block":0}}"#;

    /// Answers of the two state cert routes.
    #[derive(Default)]
    struct StateCertRoutes {
        /// Status of `v1/catchup/{epoch}/state-cert`.
        catchup: StatusCode,
        /// Status of `v1/availability/state-cert-v2/{epoch}`.
        availability: StatusCode,
        /// Time the availability route takes to answer.
        availability_delay: Duration,
    }

    /// A node serving every route except what the flags and sets take away, recording requests.
    #[derive(Clone)]
    struct FakeNode {
        /// Leaf heights the leaf range route lacks.
        missing: Arc<Mutex<BTreeSet<u64>>>,
        /// Epochs the stake table route lacks.
        missing_epochs: Arc<Mutex<BTreeSet<u64>>>,
        /// Every route answers 500 while set.
        failing: Arc<AtomicBool>,
        /// The leaf range route answers 500 while set.
        failing_leaf: Arc<AtomicBool>,
        /// Leaf range requests that answer before the rest answer 500; `None` is unlimited.
        leaf_budget: Arc<Mutex<Option<usize>>>,
        /// The light client leaf route answers 500 while set.
        failing_points: Arc<AtomicBool>,
        /// The stake table route answers 500 while set.
        failing_stake_table: Arc<AtomicBool>,
        /// Every data route answers 404 while set.
        all_404: Arc<AtomicBool>,
        /// Every route records the request and never answers while set.
        hang: Arc<AtomicBool>,
        /// The header route answers 404 while set.
        headers_missing: Arc<AtomicBool>,
        /// What the state cert routes answer.
        state_cert: Arc<Mutex<StateCertRoutes>>,
        /// Heights the cert2 route lacks.
        missing_cert2s: Arc<Mutex<BTreeSet<u64>>>,
        /// Heights whose cert2 the node has without its signatures.
        cert2s_without_signatures: Arc<Mutex<BTreeSet<u64>>>,
        /// First height with a version 0.6 header; the headers below it are version 0.4.
        first_v6_height: Arc<AtomicU64>,
        tip: Arc<AtomicU64>,
        config: Arc<Mutex<String>>,
        requests: Arc<Mutex<Vec<(Method, String)>>>,
    }

    impl FakeNode {
        /// HEAD paths requested so far.
        fn heads(&self) -> Vec<String> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(method, _)| *method == Method::HEAD)
                .map(|(_, path)| path.clone())
                .collect()
        }

        /// Requests of any method to `path`.
        fn requests_to(&self, path: &str) -> usize {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, p)| p == path)
                .count()
        }
    }

    async fn fake_route(
        State(node): State<FakeNode>,
        method: Method,
        uri: Uri,
    ) -> (StatusCode, String) {
        let path = uri.path().to_owned();
        node.requests.lock().unwrap().push((method, path.clone()));
        if node.hang.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        let flag = |flag: &AtomicBool| flag.load(Ordering::SeqCst);
        let ok = |body: &str| (StatusCode::OK, body.to_owned());
        let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        if flag(&node.failing) {
            return (StatusCode::INTERNAL_SERVER_ERROR, String::new());
        }
        match segments.as_slice() {
            ["v1", "config", "hotshot"] => ok(&node.config.lock().unwrap()),
            ["v1", "node", "block-height"] => ok(&node.tip.load(Ordering::SeqCst).to_string()),
            ["v1", "block-state", "block-height"] => ok("1000"),
            ["v1", "availability", "header", _] if flag(&node.headers_missing) => {
                (StatusCode::NOT_FOUND, String::new())
            },
            ["v1", "availability", "header", height] => {
                let height: u64 = height.parse().unwrap();
                let first_v6 = node.first_v6_height.load(Ordering::SeqCst);
                let minor = if height < first_v6 { 4 } else { 6 };
                ok(&format!(
                    r#"{{"version":{{"Version":{{"major":0,"minor":{minor}}}}},"fields":{{"timestamp":{}}}}}"#,
                    1_700_000_000 + height
                ))
            },
            ["v1", "availability", "cert2", height] => {
                let height: u64 = height.parse().unwrap();
                if node.missing_cert2s.lock().unwrap().contains(&height) {
                    return (StatusCode::NOT_FOUND, String::new());
                }
                let stripped = node.cert2s_without_signatures.lock().unwrap();
                let tag = if stripped.contains(&height) {
                    "SLH_DSA_SHA2_128F_QC_DIGEST"
                } else {
                    "SLH_DSA_SHA2_128F_QC"
                };
                ok(&format!(r#"{{"signatures":["{tag}~AA",{{"bits":4}}]}}"#))
            },
            ["v1", "light-client", "leaf", _] if flag(&node.failing_points) => {
                (StatusCode::INTERNAL_SERVER_ERROR, String::new())
            },
            ["v1", "node", "stake-table", _] if flag(&node.failing_stake_table) => {
                (StatusCode::INTERNAL_SERVER_ERROR, String::new())
            },
            ["v1", "catchup", _, "state-cert"] => {
                (node.state_cert.lock().unwrap().catchup, String::new())
            },
            ["v1", "availability", "state-cert-v2", _] => {
                let (status, delay) = {
                    let routes = node.state_cert.lock().unwrap();
                    (routes.availability, routes.availability_delay)
                };
                tokio::time::sleep(delay).await;
                (status, String::new())
            },
            _ if flag(&node.all_404) => (StatusCode::NOT_FOUND, String::new()),
            ["v1", "availability", "leaf", from, until] => {
                if flag(&node.failing_leaf) {
                    return (StatusCode::INTERNAL_SERVER_ERROR, String::new());
                }
                if let Some(left) = node.leaf_budget.lock().unwrap().as_mut() {
                    if *left == 0 {
                        return (StatusCode::INTERNAL_SERVER_ERROR, String::new());
                    }
                    *left -= 1;
                }
                let (from, until): (u64, u64) = (from.parse().unwrap(), until.parse().unwrap());
                let gap = node
                    .missing
                    .lock()
                    .unwrap()
                    .range(from..until)
                    .next()
                    .is_some();
                if gap {
                    (StatusCode::NOT_FOUND, String::new())
                } else {
                    ok("")
                }
            },
            ["v1", "node", "stake-table", epoch] => {
                let epoch: u64 = epoch.parse().unwrap();
                if node.missing_epochs.lock().unwrap().contains(&epoch) {
                    (StatusCode::NOT_FOUND, String::new())
                } else {
                    ok("")
                }
            },
            _ => ok(""),
        }
    }

    async fn serve_fake(missing: impl IntoIterator<Item = u64>) -> (WatchedNode, FakeNode) {
        let fake = FakeNode {
            missing: Arc::new(Mutex::new(missing.into_iter().collect())),
            missing_epochs: Arc::default(),
            failing: Arc::default(),
            failing_leaf: Arc::default(),
            failing_points: Arc::default(),
            failing_stake_table: Arc::default(),
            leaf_budget: Arc::default(),
            all_404: Arc::default(),
            hang: Arc::default(),
            headers_missing: Arc::default(),
            state_cert: Arc::default(),
            missing_cert2s: Arc::default(),
            cert2s_without_signatures: Arc::default(),
            first_v6_height: Arc::default(),
            tip: Arc::new(AtomicU64::new(1_000)),
            config: Arc::new(Mutex::new(CONFIG_OFF.to_owned())),
            requests: Arc::default(),
        };
        let app = Router::new().fallback(fake_route).with_state(fake.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        (WatchedNode::new(base_url).unwrap(), fake)
    }

    /// Everything a test needs around one watchdog.
    struct Harness {
        watchdog: Watchdog<ManualClock>,
        store: Store,
        registry: Registry,
        clock: ManualClock,
        tips_sender: watch::Sender<Tips>,
        tips: watch::Receiver<Tips>,
    }

    fn options(retention_blocks: Option<u64>) -> WatchOptions {
        WatchOptions {
            sweep_interval: Duration::from_secs(1),
            sweep_once: false,
            request_interval: Duration::ZERO,
            retention_blocks,
        }
    }

    impl Harness {
        /// A watchdog over an in-memory store, a manual clock and no pacing.
        async fn new(retention_blocks: Option<u64>) -> Self {
            Self::with_options(options(retention_blocks)).await
        }

        async fn with_options(options: WatchOptions) -> Self {
            Self::with_timeouts(options, ProbeTimeouts::DEFAULT).await
        }

        async fn with_timeouts(options: WatchOptions, timeouts: ProbeTimeouts) -> Self {
            let registry = Registry::new();
            let store = Store::connect(SqliteConnectOptions::from_str("sqlite::memory:").unwrap())
                .await
                .unwrap();
            let clock = ManualClock::new(DateTime::from_timestamp(1_000_000, 0).unwrap());
            let system = System {
                clock: clock.clone(),
                http: NodeHttp::new(timeouts).unwrap(),
            };
            let watchdog = Watchdog::new(
                system,
                options,
                Arc::new(WatchdogMetrics::new(&registry).unwrap()),
                store.clone(),
            );
            let (tips_sender, tips) = watch::channel(Tips::default());
            Self {
                watchdog,
                store,
                registry,
                clock,
                tips_sender,
                tips,
            }
        }

        async fn start(&self, node: WatchedNode) -> (NodeWatch<ManualClock>, ViewReceiver) {
            self.start_with(node, Epochs::Off).await
        }

        async fn start_with(
            &self,
            node: WatchedNode,
            epochs: Epochs,
        ) -> (NodeWatch<ManualClock>, ViewReceiver) {
            let (sender, receiver) = view::channel();
            self.tips_sender.send_if_modified(|tips| {
                let unknown = tips.node(&node.label).is_none();
                if unknown {
                    tips.observed(&node.label, Height(1_000));
                }
                unknown
            });
            let watch = self
                .watchdog
                .start_node(node, self.tips.clone(), epochs, sender)
                .await
                .unwrap();
            (watch, receiver)
        }

        /// A reporter over one started node.
        fn reporter(&self, node: &WatchedNode, view: &ViewReceiver) -> Reporter<ManualClock> {
            let slot = NodeViewSlot {
                node: node.clone(),
                view: view.clone(),
            };
            self.watchdog.start_reporter(self.tips.clone(), vec![slot])
        }

        /// Raises the height of `node` as the tip poller would.
        fn set_height(&self, node: &WatchedNode, height: u64) {
            self.tips_sender
                .send_modify(|tips| tips.observed(&node.label, Height(height)));
        }

        /// The value of a gauge of `node` (and `kind`, when given).
        fn gauge(&self, name: &str, node: &WatchedNode, kind: Option<&str>) -> Option<i64> {
            let wanted = |label: &prometheus::proto::LabelPair| match label.get_name() {
                "node" => label.get_value() == node.label,
                "kind" => kind == Some(label.get_value()),
                _ => true,
            };
            self.registry
                .gather()
                .iter()
                .filter(|family| family.get_name() == format!("query_watchdog_{name}"))
                .flat_map(|family| family.get_metric())
                .find(|metric| metric.get_label().iter().all(wanted))
                .map(|metric| metric.get_gauge().get_value() as i64)
        }

        /// The unlabeled `query_watchdog_not_found_units` gauge.
        fn total(&self) -> Option<i64> {
            self.registry
                .gather()
                .iter()
                .find(|family| family.get_name() == "query_watchdog_not_found_units")
                .and_then(|family| family.get_metric().first())
                .map(|metric| metric.get_gauge().get_value() as i64)
        }

        /// `query_watchdog_fetch_errors_total` summed over all nodes, kinds and statuses.
        fn fetch_errors(&self) -> u64 {
            self.registry
                .gather()
                .iter()
                .filter(|family| family.get_name() == "query_watchdog_fetch_errors_total")
                .flat_map(|family| family.get_metric())
                .map(|metric| metric.get_counter().get_value() as u64)
                .sum()
        }

        /// `query_watchdog_local_misses_total` summed over all nodes and kinds.
        fn local_misses(&self) -> u64 {
            self.registry
                .gather()
                .iter()
                .filter(|family| family.get_name() == "query_watchdog_local_misses_total")
                .flat_map(|family| family.get_metric())
                .map(|metric| metric.get_counter().get_value() as u64)
                .sum()
        }

        /// Writes `result` into the stored image of `node` at `at`, before it starts.
        async fn preload(&self, node: &WatchedNode, results: Vec<(ProbeResult, DateTime<Utc>)>) {
            let store = self.store.node(&node.label);
            let mut persisted = PersistedMissingSet::load(store, Epochs::Off).await.unwrap();
            for (result, at) in results {
                persisted
                    .apply(MissingUpdate::Observed(result), at)
                    .await
                    .unwrap();
            }
        }
    }

    fn h(range: Range<u64>) -> Range<Height> {
        Height(range.start)..Height(range.end)
    }

    fn leaf(range: Range<u64>) -> Probe {
        Probe::Range {
            kind: RangeKind::Leaf,
            heights: h(range),
        }
    }

    fn leaf_result(range: Range<u64>, observation: Observation) -> ProbeResult {
        ProbeResult::Range {
            kind: RangeKind::Leaf,
            findings: RangeFindings::uniform(h(range), observation),
        }
    }

    fn point_result(height: u64, observation: Observation) -> ProbeResult {
        ProbeResult::Point {
            kind: PointKind::LcLeafProof,
            height: Height(height),
            observation,
        }
    }

    fn leaf_missing<C: Clock>(watch: &NodeWatch<C>) -> u64 {
        watch.snapshot().tallies[0].missing_count
    }

    /// Not-found units as the reporter would count them now.
    fn not_found_units<C: Clock>(watch: &NodeWatch<C>) -> u64 {
        let now = watch.clock().now();
        watch
            .snapshot()
            .summary(watch.frontier.tip(), now)
            .not_found_units
    }

    fn is_running<C: Clock>(watch: &NodeWatch<C>) -> bool {
        matches!(watch.progress.sweep, SweepState::Running { .. })
    }

    fn is_paused<C: Clock>(watch: &NodeWatch<C>) -> bool {
        matches!(watch.gate, SweepGate::Paused { .. })
    }

    #[tokio::test]
    async fn a_failed_range_probe_is_refined_by_bisection() {
        let (node, fake) = serve_fake(103..106).await;
        let harness = Harness::new(None).await;
        let (mut watch, _view) = harness.start(node).await;

        watch.check_probe(&leaf(100..110)).await.unwrap();

        // The chunk, the prefix search for 103, the gallop at 104, 105 and 107, the binary step
        // at 106, the rest from 106.
        let expected = [
            "/v1/availability/leaf/100/110",
            "/v1/availability/leaf/100/105",
            "/v1/availability/leaf/100/102",
            "/v1/availability/leaf/100/103",
            "/v1/availability/leaf/100/104",
            "/v1/availability/leaf/104/105",
            "/v1/availability/leaf/105/106",
            "/v1/availability/leaf/107/108",
            "/v1/availability/leaf/106/107",
            "/v1/availability/leaf/106/110",
        ];
        assert_eq!(fake.heads(), expected);
        assert_eq!(
            fake.requests.lock().unwrap().len(),
            expected.len(),
            "HEADs only"
        );

        let tally = watch.snapshot().tallies.remove(0);
        assert_eq!(tally.missing_count, 3);
        assert_eq!(
            tally.oldest.unwrap().key,
            RowKey::Range {
                kind: RangeKind::Leaf,
                heights: h(103..106)
            }
        );
        let probes_total: u64 = harness
            .registry
            .gather()
            .iter()
            .filter(|family| family.get_name() == "query_watchdog_probes_total")
            .flat_map(|family| family.get_metric())
            .map(|metric| metric.get_counter().get_value() as u64)
            .sum();
        assert_eq!(probes_total, 10);
    }

    #[tokio::test]
    async fn a_gap_counts_at_once_then_clears_as_the_node_fills_it() {
        let (node, fake) = serve_fake(750..760).await;
        let capture = Capture::default();
        let _guard = capture.install();
        let harness = Harness::new(None).await;
        let (mut watch, view) = harness.start(node.clone()).await;
        let mut reporter = harness.reporter(&node, &view);

        // The chunk probe finds the exact gap; two retries bring it to 3 404s.
        watch.check_probe(&leaf(700..800)).await.unwrap();
        assert_eq!(leaf_missing(&watch), 10);
        reporter.tick(1).unwrap();
        assert_eq!(harness.total(), Some(0));
        for _ in 0..2 {
            harness.clock.advance(Duration::from_secs(10));
            assert_eq!(watch.retry_step().await.unwrap(), 1);
        }
        reporter.tick(2).unwrap();
        assert_eq!(harness.total(), Some(10));

        // A node that answers 500 is unhealthy, not missing data: the 404 row stays confirmed.
        fake.failing.store(true, Ordering::SeqCst);
        harness.clock.advance(Duration::from_secs(61));
        watch.retry_step().await.unwrap();
        assert_eq!(not_found_units(&watch), 10);
        assert_eq!(watch.counters.errors.failures().is_empty(), false);
        fake.failing.store(false, Ordering::SeqCst);

        // The node fills the gap: the representative is found present, the row is gone.
        fake.missing.lock().unwrap().clear();
        harness.clock.advance(Duration::from_secs(61));
        watch.retry_step().await.unwrap();
        assert_eq!(leaf_missing(&watch), 0);
        reporter.tick(3).unwrap();
        assert_eq!(harness.total(), Some(0));
        assert!(capture.with_message("missing data").is_empty());
    }

    /// `count` confirmed-to-be rows of the point kind at heights `1..=count`.
    async fn add_confirming_points(watch: &mut NodeWatch<ManualClock>, count: u64) {
        for height in 1..=count {
            let now = watch.clock().now();
            let result = point_result(height, Observation::NotFound);
            watch
                .missing
                .apply(MissingUpdate::Observed(result), now)
                .await
                .unwrap();
        }
        watch.clock().sleep(Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn the_retries_stop_at_their_budget() {
        let (node, _fake) = serve_fake([]).await;
        let harness = Harness::with_options(WatchOptions {
            request_interval: Duration::from_secs(2),
            ..options(None)
        })
        .await;
        let (mut watch, _view) = harness.start(node).await;
        add_confirming_points(&mut watch, 10).await;

        // 2 s per request against a budget of 5 s: probes at 0, 2 and 4 s.
        assert_eq!(watch.retry_step().await.unwrap(), 3);
        assert_eq!(watch.missing.set().rows().count(), 7, "present points go");
    }

    #[tokio::test]
    async fn a_500_on_a_404_row_is_retried_once_and_then_waits() {
        let (node, fake) = serve_fake(750..760).await;
        let harness = Harness::with_options(WatchOptions {
            request_interval: Duration::from_secs(1),
            ..options(None)
        })
        .await;
        let (mut watch, _view) = harness.start(node).await;
        watch.check_probe(&leaf(700..800)).await.unwrap();
        for _ in 0..2 {
            harness.clock.advance(Duration::from_secs(10));
            watch.retry_step().await.unwrap();
        }
        harness.clock.advance(Duration::from_secs(120));

        fake.failing.store(true, Ordering::SeqCst);
        assert_eq!(watch.retry_step().await.unwrap(), 1);
        assert_eq!(
            watch.retry_step().await.unwrap(),
            0,
            "the row waits for its next retry"
        );
        let row = watch.missing.set().rows().next().unwrap();
        assert!(row.state.is_confirmed());
        assert_eq!(row.state.probe_count().get(), 3);
        assert_eq!(row.state.retry().delay, RetryDelay::from_secs(40).unwrap());
        assert!(row.state.retry().next_at > watch.clock().now());
        assert!(watch.recovery.is_empty());
    }

    /// Preloads `count` confirmed `lc_leaf_proof` rows at heights `1..=count` into the image.
    async fn preload_confirmed_points(harness: &Harness, node: &WatchedNode, count: u64) {
        let start = harness.clock.now();
        let mut results = Vec::new();
        for _ in 0..5 {
            let marks: Vec<_> = (1..=count)
                .map(|height| point_result(height, Observation::NotFound))
                .collect();
            results.extend(marks.into_iter().map(|result| (result, start)));
        }
        harness.preload(node, results).await;
    }

    #[tokio::test]
    async fn only_the_representative_is_retried_until_it_is_found_present() {
        let (node, fake) = serve_fake([]).await;
        let harness = Harness::with_options(WatchOptions {
            request_interval: Duration::from_secs(1),
            ..options(None)
        })
        .await;
        preload_confirmed_points(&harness, &node, 40).await;
        let (mut watch, view) = harness.start(node).await;
        fake.all_404.store(true, Ordering::SeqCst);

        harness.clock.advance(Duration::from_secs(61));
        assert_eq!(watch.retry_step().await.unwrap(), 1, "only the oldest row");
        assert_eq!(fake.heads(), ["/v1/light-client/leaf/1"]);
        assert_eq!(
            watch.retry_step().await.unwrap(),
            0,
            "its next_at is a minute away"
        );
        harness.clock.advance(Duration::from_secs(61));
        assert_eq!(watch.retry_step().await.unwrap(), 1);

        // The node serves again: the representative, then the others once each at the budget.
        fake.all_404.store(false, Ordering::SeqCst);
        fake.requests.lock().unwrap().clear();
        harness.clock.advance(Duration::from_secs(61));
        let mut sent = vec![watch.retry_step().await.unwrap()];
        while watch.missing.set().rows().count() > 0 {
            sent.push(watch.retry_step().await.unwrap());
            assert!(sent.len() < 20, "{sent:?}");
        }
        assert_eq!(sent, [5; 8], "40 rows at 5 per step");
        let heads = fake.heads();
        let distinct: BTreeSet<_> = heads.iter().collect();
        assert_eq!(heads.len(), 40);
        assert_eq!(distinct.len(), 40, "no row twice");
        let view = view.borrow();
        let tallies = &view.as_ref().unwrap().tallies;
        assert!(tallies.iter().all(|t| t.missing_count == 0));
    }

    #[tokio::test]
    async fn due_unconfirmed_rows_do_not_starve_the_representative() {
        let (node, fake) = serve_fake([]).await;
        let harness = Harness::with_options(WatchOptions {
            request_interval: Duration::from_secs(1),
            ..options(None)
        })
        .await;
        preload_confirmed_points(&harness, &node, 1).await;
        let (mut watch, _view) = harness.start(node).await;
        fake.all_404.store(true, Ordering::SeqCst);
        let now = watch.clock().now();
        for height in 100..120 {
            let result = point_result(height, Observation::NotFound);
            watch
                .missing
                .apply(MissingUpdate::Observed(result), now)
                .await
                .unwrap();
        }
        harness.clock.advance(Duration::from_secs(61));

        watch.retry_step().await.unwrap();
        assert_eq!(fake.heads()[0], "/v1/light-client/leaf/1");
    }

    #[tokio::test]
    async fn a_new_gap_is_confirmed_whatever_the_number_of_confirmed_rows() {
        let (node, fake) = serve_fake([]).await;
        let harness = Harness::with_options(WatchOptions {
            request_interval: Duration::from_secs(1),
            ..options(None)
        })
        .await;
        // 1000 confirmed leaf rows of 10 heights, none touching.
        let mut findings = RangeFindings::new(h(0..20_000));
        for i in 0..1_000u64 {
            findings.mark(h(i * 20..i * 20 + 10), Observation::NotFound);
        }
        let start = harness.clock.now();
        let rows = ProbeResult::Range {
            kind: RangeKind::Leaf,
            findings,
        };
        harness
            .preload(&node, (0..5).map(|_| (rows.clone(), start)).collect())
            .await;
        let (mut watch, _view) = harness.start(node).await;
        fake.all_404.store(true, Ordering::SeqCst);
        harness.clock.advance(Duration::from_secs(61));

        let now = watch.clock().now();
        watch
            .missing
            .apply(
                MissingUpdate::Observed(point_result(5, Observation::NotFound)),
                now,
            )
            .await
            .unwrap();
        let fresh_since = watch.clock().now();
        let fresh_state = |watch: &NodeWatch<ManualClock>| {
            watch
                .missing
                .set()
                .rows()
                .find(|row| row.key.kind() == DataKind::LcLeafProof)
                .unwrap()
                .state
        };
        while {
            watch.retry_step().await.unwrap();
            !fresh_state(&watch).is_confirmed()
        } {
            harness.clock.advance(Duration::from_secs(1));
            assert!(
                watch.clock().now() - fresh_since < TimeDelta::seconds(30),
                "not confirmed in time"
            );
        }
        assert!(
            watch.clock().now() - fresh_since <= TimeDelta::seconds(17),
            "confirmed at {}",
            watch.clock().now() - fresh_since
        );
        let heads = fake.heads();
        let leaf_heads: Vec<_> = heads
            .iter()
            .filter(|path| path.starts_with("/v1/availability/leaf"))
            .collect();
        assert_eq!(
            leaf_heads,
            [
                "/v1/availability/leaf/0/10",
                "/v1/availability/leaf/0/1",
                "/v1/availability/leaf/9/10"
            ],
            "the representative and its two end checks"
        );
        assert_eq!(
            heads
                .iter()
                .filter(|p| p.starts_with("/v1/light-client"))
                .count(),
            2
        );
        assert_eq!(heads.len(), 5, "no other request");
    }

    #[tokio::test]
    async fn a_one_time_sweep_ends_in_done_and_stays_quiet() {
        let (node, _fake) = serve_fake([]).await;
        let harness = Harness::with_options(WatchOptions {
            sweep_interval: Duration::from_secs(3_600),
            sweep_once: true,
            ..options(Some(200))
        })
        .await;
        let (mut watch, _view) = harness.start(node).await;

        for _ in 0..5 {
            watch.sweep_step().await.unwrap();
        }
        let stored = watch.store.load_progress().await.unwrap().unwrap();
        assert!(
            matches!(stored.sweep, SweepState::Done { .. }),
            "{stored:?}"
        );
        assert!(stored.sweep.last_completed().is_some());
        assert_eq!(watch.sweep_step().await.unwrap(), 0);
        assert!(matches!(watch.progress.sweep, SweepState::Done { .. }));

        // Without the flag the next sweep is scheduled after the last one.
        watch.watchdog.options.sweep_once = false;
        assert_eq!(watch.sweep_step().await.unwrap(), 0);
        let SweepState::Waiting { last } = watch.progress.sweep else {
            panic!("{:?}", watch.progress.sweep);
        };
        assert_eq!(
            watch
                .progress
                .sweep
                .next_start(watch.watchdog.options.sweep_schedule()),
            Some(last.started_at + TimeDelta::seconds(3_600))
        );
    }

    #[tokio::test]
    async fn a_sweep_that_ends_before_it_started_is_not_an_error() {
        let (node, _fake) = serve_fake([]).await;
        let harness = Harness::new(Some(200)).await;
        let (mut watch, _view) = harness.start(node).await;
        watch.sweep_step().await.unwrap();
        let SweepState::Running {
            sweep,
            last_completed_at,
        } = watch.progress.sweep
        else {
            panic!("running");
        };
        let sweep = RunningSweep {
            started_at: watch.clock().now() + TimeDelta::hours(1),
            ..sweep
        };
        watch.progress.sweep = SweepState::Running {
            sweep,
            last_completed_at,
        };
        watch.finish_sweep(sweep).await.unwrap();
        let SweepState::Waiting { last } = watch.progress.sweep else {
            panic!("{:?}", watch.progress.sweep);
        };
        assert!(last.completed_at < last.started_at);
    }

    #[tokio::test]
    async fn the_sweep_pauses_while_a_chunk_fails_and_resumes_after() {
        let (node, fake) = serve_fake([905]).await;
        let harness = Harness::new(Some(200)).await;
        let (mut watch, _view) = harness.start(node).await;

        // A retry probe that fails neither sets nor clears the pause.
        fake.failing.store(true, Ordering::SeqCst);
        let failed = watch.check_probe(&leaf(900..910)).await.unwrap();
        assert_eq!(failed.health(), RequestHealth::Failed);
        assert!(!is_paused(&watch));

        // A failing sweep chunk pauses; the sweep started without the gate and goes no further.
        assert!(watch.sweep_step().await.unwrap() > 0);
        assert!(is_paused(&watch));
        assert_eq!(watch.sweep_step().await.unwrap(), 0);
        assert!(is_running(&watch));

        // A retry probe that answers does not resume it; the recheck chunk after a minute does.
        fake.failing.store(false, Ordering::SeqCst);
        let answered = watch.check_probe(&leaf(900..910)).await.unwrap();
        assert_eq!(answered.health(), RequestHealth::Answered);
        assert!(is_paused(&watch));
        harness.clock.advance(Duration::from_secs(60));
        assert!(watch.sweep_step().await.unwrap() > 0);
        assert!(!is_paused(&watch));
    }

    #[tokio::test]
    async fn a_failed_follow_chunk_pauses_the_sweep() {
        let (node, fake) = serve_fake([]).await;
        let harness = Harness::new(Some(200)).await;
        let window = harness.watchdog.options.sweep_window();
        let (mut watch, _view) = harness.start(node).await;

        fake.failing.store(true, Ordering::SeqCst);
        watch.frontier = Frontier::new(Height(1_500), window);
        assert_eq!(watch.follow_step().await.unwrap(), 4);
        assert!(is_paused(&watch));
        assert_eq!(watch.sweep_step().await.unwrap(), 0);
        assert!(is_running(&watch), "the sweep starts without the gate");

        // A follow chunk that answers opens the gate.
        fake.failing.store(false, Ordering::SeqCst);
        watch.follow_step().await.unwrap();
        assert!(!is_paused(&watch));
        assert!(watch.sweep_step().await.unwrap() > 0);
    }

    #[tokio::test]
    async fn one_failed_probe_in_a_chunk_pauses_the_sweep_until_a_chunk_is_fully_answered() {
        let (node, fake) = serve_fake([]).await;
        let harness = Harness::new(Some(200)).await;
        let (mut watch, _view) = harness.start(node).await;

        // The leaf probe, first of four, fails; the three after it answer.
        fake.failing_leaf.store(true, Ordering::SeqCst);
        assert!(watch.sweep_step().await.unwrap() > 0);
        assert!(is_paused(&watch), "any failed probe pauses");
        assert_eq!(watch.sweep_step().await.unwrap(), 0);

        fake.failing_leaf.store(false, Ordering::SeqCst);
        harness.clock.advance(Duration::from_secs(60));
        assert!(watch.sweep_step().await.unwrap() > 0);
        assert!(!is_paused(&watch));
    }

    #[tokio::test]
    async fn a_paused_sweep_rechecks_the_node_once_a_minute_and_resumes() {
        let (node, fake) = serve_fake([]).await;
        let harness = Harness::new(Some(400)).await;
        let (mut watch, _view) = harness.start(node).await;

        fake.failing.store(true, Ordering::SeqCst);
        assert!(watch.sweep_step().await.unwrap() > 0);
        assert!(is_paused(&watch));
        assert_eq!(watch.sweep_step().await.unwrap(), 0, "within the minute");

        // After the minute one chunk goes out; the node still fails, so the pause stays.
        harness.clock.advance(Duration::from_secs(60));
        assert!(watch.sweep_step().await.unwrap() > 0);
        assert!(is_paused(&watch));
        assert_eq!(
            watch.sweep_step().await.unwrap(),
            0,
            "the next recheck is a minute away"
        );

        // The node recovers; the next recheck chunk clears the pause and the sweep goes on.
        fake.failing.store(false, Ordering::SeqCst);
        harness.clock.advance(Duration::from_secs(60));
        assert!(watch.sweep_step().await.unwrap() > 0);
        assert!(!is_paused(&watch));
        assert!(watch.sweep_step().await.unwrap() > 0);
    }

    #[tokio::test]
    async fn a_recheck_is_kept_while_the_sweep_waits() {
        let (node, _fake) = serve_fake([]).await;
        let harness = Harness::with_options(WatchOptions {
            sweep_interval: Duration::from_secs(3_600),
            ..options(Some(200))
        })
        .await;
        let (mut watch, _view) = harness.start(node).await;
        let started_at = watch.clock().now() - TimeDelta::minutes(1);
        watch.progress.sweep = SweepState::Waiting {
            last: CompletedSweep {
                started_at,
                completed_at: started_at,
            },
        };
        let paused = SweepGate::Paused {
            recheck_at: watch.clock().instant() - Duration::from_secs(1),
        };
        watch.gate = paused;

        assert_eq!(watch.sweep_step().await.unwrap(), 0);
        assert_eq!(watch.gate, paused, "the recheck is not spent");

        harness.clock.advance(Duration::from_secs(3_600));
        assert!(watch.sweep_step().await.unwrap() > 0);
        assert!(!is_paused(&watch));
    }

    #[tokio::test]
    async fn a_failed_refinement_fails_the_probe() {
        let (node, fake) = serve_fake([905]).await;
        let harness = Harness::new(Some(200)).await;
        let (mut watch, _view) = harness.start(node).await;

        // The chunk HEAD says 404, the first bisection HEAD fails with 500.
        *fake.leaf_budget.lock().unwrap() = Some(1);
        let result = watch.check_probe(&leaf(900..910)).await.unwrap();
        assert_eq!(result.health(), RequestHealth::Failed);
        assert_eq!(watch.counters.errors.failures().is_empty(), false);
        let row = watch.missing.set().rows().next().unwrap();
        assert!(matches!(row.state, UnitState::Failed { .. }));
        assert_eq!(row.key.units(), 900..910);
    }

    #[tokio::test]
    async fn a_fresh_node_follows_from_where_its_sweep_ends() {
        let (node, _fake) = serve_fake([]).await;
        let harness = Harness::new(Some(300)).await;
        let (watch, _view) = harness.start(node).await;
        assert_eq!(watch.frontier.sweep_range().end, Height(990));
        assert_eq!(watch.progress.follow_next_height, Height(990));
    }

    #[tokio::test]
    async fn sweep_once_starts_the_one_sweep_at_once_whatever_the_schedule() {
        let (node, _fake) = serve_fake([]).await;
        for (sweep_once, expect_running) in [(false, false), (true, true)] {
            let harness = Harness::with_options(WatchOptions {
                sweep_interval: Duration::from_secs(3_600),
                sweep_once,
                ..options(Some(200))
            })
            .await;
            let (mut watch, _view) = harness.start(node.clone()).await;
            // Waiting with the latest sweep started a minute ago: not due for an hour.
            let started_at = watch.clock().now() - TimeDelta::minutes(1);
            watch.progress.sweep = SweepState::Waiting {
                last: CompletedSweep {
                    started_at,
                    completed_at: started_at,
                },
            };
            watch.sweep_step().await.unwrap();
            assert_eq!(
                is_running(&watch),
                expect_running,
                "sweep_once {sweep_once}"
            );
        }
    }

    #[test]
    fn durations_above_a_year_are_rejected_at_parse_time() {
        assert!(parse_year_bounded_duration("60s").is_ok());
        assert!(parse_year_bounded_duration("1year").is_ok());
        assert!(parse_year_bounded_duration("13months").is_err());
        assert!(parse_year_bounded_duration("400000000years").is_err());
    }

    #[test]
    fn the_sweep_interval_defaults_to_a_week() {
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            watch: WatchOptions,
        }
        let cli = <Cli as clap::Parser>::parse_from(["test"]);
        assert!(
            <Cli as clap::Parser>::try_parse_from(["test", "--alert-missing-after", "60s"])
                .is_err()
        );
        assert_eq!(
            cli.watch.sweep_interval,
            Duration::from_secs(7 * 24 * 3_600)
        );
        assert_eq!(
            humantime::format_duration(cli.watch.sweep_interval).to_string(),
            "7days"
        );
    }

    #[tokio::test]
    async fn reset_state_deletes_everything_and_the_node_starts_fresh() {
        let (node, _fake) = serve_fake([]).await;
        let harness = Harness::new(None).await;
        let node_store = harness.store.node(&node.label);
        harness.start(node.clone()).await;
        assert!(node_store.load_progress().await.unwrap().is_some());

        harness.watchdog.reset_state().await.unwrap();
        assert!(node_store.load_progress().await.unwrap().is_none());
        harness.start(node).await;
        assert!(node_store.load_progress().await.unwrap().is_some());
    }

    #[tokio::test]
    async fn the_watch_loop_follows_sweeps_confirms_and_trims() {
        let (node, _fake) = serve_fake(750..760).await;
        let harness = Harness::new(Some(300)).await;
        let window = harness.watchdog.options.sweep_window();
        let (mut watch, _view) = harness.start(node).await;

        // Follow stays the margin behind the tip, so nothing is probed yet.
        assert_eq!(watch.follow_step().await.unwrap(), 0);

        // The sweep covers `[700, 990)` in chunks, finds the gap exactly, then waits.
        for _ in 0..5 {
            watch.sweep_step().await.unwrap();
        }
        let stored = watch.store.load_progress().await.unwrap().unwrap();
        assert!(
            matches!(stored.sweep, SweepState::Waiting { .. }),
            "{stored:?}"
        );
        assert_eq!(leaf_missing(&watch), 10);
        assert_eq!(watch.snapshot().tallies[0].kind, DataKind::Leaf);

        // Two more 404 probes make the row confirmed: old enough, below the margin.
        for _ in 0..2 {
            watch.check_probe(&leaf(750..760)).await.unwrap();
        }
        assert_eq!(not_found_units(&watch), 10);
        watch.frontier = Frontier::new(Height(755), window);
        assert_eq!(not_found_units(&watch), 0, "inside the tip margin");

        // A later tip moves follow and the window; rows below the window are forgotten.
        watch.frontier = Frontier::new(Height(1_500), window);
        assert_eq!(watch.follow_step().await.unwrap(), 4);
        assert_eq!(watch.progress.follow_next_height, Height(1_090));
        watch.trim_step().await.unwrap();
        assert_eq!(watch.counters.forgotten_rows, 1);
        assert_eq!(watch.progress.follow_next_height, Height(1_200));
        assert_eq!(
            watch.store.load_progress().await.unwrap().unwrap(),
            watch.progress
        );
        assert_eq!(leaf_missing(&watch), 0);
        // The trim runs once per window start.
        watch.trim_step().await.unwrap();
        assert_eq!(watch.counters.forgotten_rows, 1);
    }

    #[tokio::test]
    async fn a_restarted_watch_loads_the_image_of_the_first() {
        let (node, _fake) = serve_fake(750..760).await;
        let harness = Harness::new(None).await;
        let (mut first, _view) = harness.start(node.clone()).await;
        first.check_probe(&leaf(700..800)).await.unwrap();
        first.sweep_step().await.unwrap();

        let (second, _view) = harness.start(node).await;
        let first_rows: Vec<_> = first.missing.set().rows().collect();
        let second_rows: Vec<_> = second.missing.set().rows().collect();
        assert!(!first_rows.is_empty());
        assert_eq!(second_rows, first_rows);
        assert_eq!(second.progress, first.progress);
    }

    #[tokio::test]
    async fn the_watch_publishes_after_a_step() {
        let (node, _fake) = serve_fake([1_000]).await;
        let harness = Harness::new(None).await;
        let (mut watch, view) = harness.start(node).await;
        {
            let first = view.borrow();
            let first = first
                .as_ref()
                .expect("the first view is published at start");
            assert_eq!(first.frontier.tip(), Height(1_000));
            assert_eq!(first.progress, watch.progress);
        }
        harness.clock.advance(Duration::from_secs(7));
        watch.frontier = Frontier::new(Height(1_100), WatchOptions::sweep_window(&options(None)));
        watch.follow_step().await.unwrap();
        {
            let published = view.borrow();
            let published = published.as_ref().unwrap();
            assert_eq!(published.listed.total, 1);
            assert_eq!(published.tallies[0].missing_count, 1);
            assert_eq!(published.progress.follow_next_height, Height(1_090));
            assert_eq!(published.published_at, watch.clock().now());
        }
    }

    #[tokio::test]
    async fn the_loop_follows_sweeps_retries_and_publishes() {
        let (node, _fake) = serve_fake(750..753).await;
        let harness = Harness::with_options(WatchOptions {
            sweep_once: true,
            ..options(Some(300))
        })
        .await;
        let (watch, view) = harness.start(node).await;
        let task = tokio::spawn(watch.run());
        let done = async {
            loop {
                {
                    let view = view.borrow();
                    let view = view.as_ref().unwrap();
                    let swept = matches!(view.progress.sweep, SweepState::Done { .. });
                    if swept
                        && view.tallies[0].missing_count == 3
                        && view.progress.follow_next_height == Height(990)
                    {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), done)
            .await
            .expect("the loop sweeps and publishes");
        assert!(!task.is_finished(), "{:?}", task.is_finished());
        task.abort();
    }

    #[tokio::test]
    async fn the_tip_poller_publishes_the_max_and_keeps_it_when_no_node_answers() {
        let (first, fake_first) = serve_fake([]).await;
        let (second, fake_second) = serve_fake([]).await;
        fake_first.tip.store(5, Ordering::SeqCst);
        fake_second.tip.store(7, Ordering::SeqCst);
        let (first_label, second_label) = (first.label.clone(), second.label.clone());
        let harness = Harness::new(None).await;
        let (poller, mut tip) = harness
            .watchdog
            .start_tip_poller(vec![first, second])
            .await
            .unwrap();
        assert_eq!(tip.borrow().max(), Height(7));
        assert_eq!(tip.borrow().node(&first_label), Some(Height(5)));
        assert_eq!(tip.borrow().node_lag_blocks(&first_label), 2);

        fake_first.tip.store(9, Ordering::SeqCst);
        fake_second.tip.store(8, Ordering::SeqCst);
        let task = tokio::spawn(poller.run());
        tokio::time::timeout(Duration::from_secs(5), tip.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(tip.borrow_and_update().max(), Height(9));
        assert_eq!(tip.borrow().node(&second_label), Some(Height(8)));

        let before = fake_first.requests_to("/v1/node/block-height");
        fake_first.failing.store(true, Ordering::SeqCst);
        fake_second.failing.store(true, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(5), async {
            while fake_first.requests_to("/v1/node/block-height") < before + 3
                || fake_second.requests_to("/v1/node/block-height") < before + 3
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(tip.borrow().max(), Height(9));
        task.abort();
    }

    #[tokio::test]
    async fn an_epoch_object_missing_on_the_node_is_counted_in_the_gauge() {
        let (node, fake) = serve_fake([]).await;
        *fake.config.lock().unwrap() =
            r#"{"config":{"epoch_height":30,"epoch_start_block":61}}"#.to_owned();
        fake.missing_epochs.lock().unwrap().insert(5);
        fake.tip.store(300, Ordering::SeqCst);
        let harness = Harness::new(None).await;
        harness.set_height(&node, 300);
        let epochs = harness
            .watchdog
            .fetch_epochs(std::slice::from_ref(&node))
            .await
            .unwrap();
        assert!(matches!(epochs, Epochs::On(_)));
        let (mut watch, view) = harness.start_with(node.clone(), epochs).await;
        let mut reporter = harness.reporter(&node, &view);

        for _ in 0..6 {
            watch.sweep_step().await.unwrap();
        }
        assert!(matches!(watch.progress.sweep, SweepState::Waiting { .. }));
        for _ in 0..2 {
            harness.clock.advance(Duration::from_secs(61));
            watch.retry_step().await.unwrap();
        }
        reporter.tick(1).unwrap();
        assert_eq!(harness.total(), Some(1));
        let view = view.borrow();
        let view = view.as_ref().unwrap();
        let summary = view.summary(Height(300), watch.clock().now());
        let stake = summary
            .kinds
            .iter()
            .find(|kind| kind.kind == DataKind::StakeTable)
            .unwrap();
        assert_eq!(stake.missing_count, 1);
        assert_eq!(summary.not_found_units, 1);
        let route = view.listed.shown[0].key.first_probe().route();
        assert!(route.ends_with("v1/node/stake-table/5"), "{route}");
        let page = Page {
            nodes: &[(&node, Some(view))],
            block_times: &BlockTimes::default(),
            generated_at: watch.clock().now(),
        }
        .render();
        assert!(page.contains("v1/node/stake-table/5"), "{page}");
    }

    #[tokio::test]
    async fn a_missing_boundary_cert2_counts_unless_the_block_predates_cert2s() {
        let (node, fake) = serve_fake([]).await;
        *fake.config.lock().unwrap() =
            r#"{"config":{"epoch_height":30,"epoch_start_block":61}}"#.to_owned();
        fake.tip.store(300, Ordering::SeqCst);
        fake.first_v6_height.store(150, Ordering::SeqCst);
        fake.missing_cert2s
            .lock()
            .unwrap()
            .extend([90, 120, 180, 181]);
        fake.cert2s_without_signatures.lock().unwrap().insert(210);
        let harness = Harness::new(None).await;
        harness.set_height(&node, 300);
        let epochs = harness
            .watchdog
            .fetch_epochs(std::slice::from_ref(&node))
            .await
            .unwrap();
        let (mut watch, _view) = harness.start_with(node.clone(), epochs).await;

        while !matches!(watch.progress.sweep, SweepState::Waiting { .. }) {
            watch.sweep_step().await.unwrap();
        }
        let missing: Vec<_> = watch.missing.set().rows().map(|row| row.key).collect();
        assert_eq!(
            missing,
            [180, 210].map(|height| RowKey::Point {
                kind: PointKind::BoundaryCert2,
                height: Height(height),
            })
        );
        assert_eq!(not_found_units(&watch), 2);

        // Without a header the block may be one that has a cert2, so the 404 stands.
        fake.headers_missing.store(true, Ordering::SeqCst);
        let probe = Probe::Point {
            kind: PointKind::BoundaryCert2,
            height: Height(90),
        };
        let ProbeResult::Point { observation, .. } = watch.observe(&probe).await else {
            panic!("a point probe observes a point");
        };
        assert_eq!(observation, Observation::NotFound);
    }

    const CERT_PROBE: Probe = Probe::Epoch {
        kind: EpochKind::StateCert,
        epoch: Epoch(5),
    };

    /// `observe` of a state cert probe against a node answering `catchup` and `availability`
    /// (after `delay`), with the peer fetch timeout at 200 ms; the observation, the number of
    /// requests, and the local misses.
    async fn observe_state_cert(
        catchup: StatusCode,
        availability: StatusCode,
        delay: Duration,
    ) -> (Observation, usize, u64) {
        let (node, fake) = serve_fake([]).await;
        *fake.state_cert.lock().unwrap() = StateCertRoutes {
            catchup,
            availability,
            availability_delay: delay,
        };
        let timeouts = ProbeTimeouts {
            peer_fetch_head: Duration::from_millis(200),
            ..ProbeTimeouts::DEFAULT
        };
        let harness = Harness::with_timeouts(options(None), timeouts).await;
        let (mut watch, _view) = harness.start(node.clone()).await;
        let result = watch.observe(&CERT_PROBE).await;
        let ProbeResult::Epoch { observation, .. } = result else {
            panic!("an epoch probe observes an epoch");
        };
        let requests = fake.requests_to("/v1/catchup/5/state-cert")
            + fake.requests_to("/v1/availability/state-cert-v2/5");
        (observation, requests, harness.local_misses())
    }

    #[tokio::test]
    async fn a_stored_state_cert_is_present_after_one_request() {
        let (observation, requests, misses) =
            observe_state_cert(StatusCode::OK, StatusCode::NOT_FOUND, Duration::ZERO).await;
        assert_eq!(
            (observation, requests, misses),
            (Observation::Present, 1, 0)
        );
    }

    #[tokio::test]
    async fn a_state_cert_fetched_from_peers_is_present_and_a_local_miss() {
        let (observation, requests, misses) = observe_state_cert(
            StatusCode::NOT_FOUND,
            StatusCode::OK,
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(
            (observation, requests, misses),
            (Observation::Present, 2, 1)
        );
    }

    #[tokio::test]
    async fn a_state_cert_no_peer_has_is_not_found_whatever_the_status() {
        for availability in [StatusCode::INTERNAL_SERVER_ERROR, StatusCode::NOT_FOUND] {
            let (observation, requests, misses) =
                observe_state_cert(StatusCode::NOT_FOUND, availability, Duration::ZERO).await;
            assert_eq!(
                (observation, requests, misses),
                (Observation::NotFound, 2, 0)
            );
        }
    }

    #[tokio::test]
    async fn a_state_cert_fetch_slower_than_the_timeout_is_not_found() {
        let (observation, requests, misses) = observe_state_cert(
            StatusCode::NOT_FOUND,
            StatusCode::OK,
            Duration::from_millis(600),
        )
        .await;
        assert_eq!(
            (observation, requests, misses),
            (Observation::NotFound, 2, 0)
        );
    }

    #[tokio::test]
    async fn a_state_cert_fetch_that_cannot_be_served_is_not_found_whatever_the_status() {
        for availability in [
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::BAD_GATEWAY,
            StatusCode::TOO_MANY_REQUESTS,
        ] {
            let (observation, requests, misses) =
                observe_state_cert(StatusCode::NOT_FOUND, availability, Duration::ZERO).await;
            assert_eq!(
                (observation, requests, misses),
                (Observation::NotFound, 2, 0)
            );
        }
    }

    /// A node that answers 404 to every request except the peer fetch route, where it closes the
    /// connection without a reply.
    async fn dropping_node() -> WatchedNode {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buffer = [0; 1024];
                    let read = socket.read(&mut buffer).await.unwrap();
                    if !String::from_utf8_lossy(&buffer[..read]).contains("state-cert-v2") {
                        let reply = "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: \
                                     close\r\n\r\n";
                        socket.write_all(reply.as_bytes()).await.unwrap();
                    }
                });
            }
        });
        WatchedNode::new(url).unwrap()
    }

    #[tokio::test]
    async fn a_dropped_connection_on_the_peer_fetch_keeps_the_404() {
        let node = dropping_node().await;
        let harness = Harness::new(None).await;
        let (mut watch, _view) = harness.start(node).await;
        let result = watch.observe(&CERT_PROBE).await;
        let ProbeResult::Epoch { observation, .. } = result else {
            panic!("an epoch probe observes an epoch");
        };
        assert_eq!(observation, Observation::NotFound);
        assert_eq!(harness.local_misses(), 0);
    }

    #[tokio::test]
    async fn a_state_cert_confirmed_missing_is_healed_by_the_peer_fetch() {
        let (node, fake) = serve_fake([]).await;
        *fake.config.lock().unwrap() =
            r#"{"config":{"epoch_height":30,"epoch_start_block":61}}"#.to_owned();
        fake.tip.store(300, Ordering::SeqCst);
        *fake.state_cert.lock().unwrap() = StateCertRoutes {
            catchup: StatusCode::NOT_FOUND,
            availability: StatusCode::NOT_FOUND,
            availability_delay: Duration::ZERO,
        };
        let harness = Harness::new(None).await;
        harness.set_height(&node, 300);
        let epochs = harness
            .watchdog
            .fetch_epochs(std::slice::from_ref(&node))
            .await
            .unwrap();
        let (mut watch, view) = harness.start_with(node.clone(), epochs).await;
        let mut reporter = harness.reporter(&node, &view);
        let missing = || harness.gauge("missing", &node, Some("state_cert"));

        for _ in 0..3 {
            watch.check_probe(&CERT_PROBE).await.unwrap();
            harness.clock.advance(Duration::from_secs(10));
        }
        watch.publish();
        reporter.tick(1).unwrap();
        assert_eq!(harness.total(), Some(1));
        assert_eq!(missing(), Some(1));

        fake.state_cert.lock().unwrap().availability = StatusCode::OK;
        watch.check_probe(&CERT_PROBE).await.unwrap();
        watch.publish();
        reporter.tick(2).unwrap();
        assert_eq!(harness.total(), Some(0));
        assert_eq!(missing(), Some(0));
        assert_eq!(harness.local_misses(), 1);
    }

    #[tokio::test]
    async fn a_failing_catchup_route_fails_the_state_cert_without_the_second_request() {
        let (observation, requests, misses) = observe_state_cert(
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::OK,
            Duration::ZERO,
        )
        .await;
        assert!(
            matches!(observation, Observation::Failed(_)),
            "{observation:?}"
        );
        assert_eq!((requests, misses), (1, 0));
    }

    #[tokio::test]
    async fn a_node_answering_404_everywhere_is_counted_as_missing() {
        let (node, fake) = serve_fake([]).await;
        fake.all_404.store(true, Ordering::SeqCst);
        let harness = Harness::new(None).await;
        let window = harness.watchdog.options.sweep_window();
        let (mut watch, view) = harness.start(node.clone()).await;
        let mut reporter = harness.reporter(&node, &view);

        watch.frontier = Frontier::new(Height(1_100), window);
        watch.follow_step().await.unwrap();
        for delay in [5, 10] {
            harness.clock.advance(Duration::from_secs(delay));
            watch.retry_step().await.unwrap();
        }
        harness.set_height(&node, 1_100);
        reporter.tick(1).unwrap();
        assert!(harness.total().unwrap() > 0);
    }

    /// The clock times of the `summary` events of `capture`.
    fn summaries(capture: &Capture) -> Vec<DateTime<Utc>> {
        capture
            .with_message("summary")
            .into_iter()
            .map(|event| {
                assert!(!event.fields.contains_key("confirmed_missing"));
                event.at.unwrap()
            })
            .collect()
    }

    #[tokio::test]
    async fn the_reporter_writes_gauges_every_tick_and_logs_every_fourth() {
        let (node, _fake) = serve_fake([]).await;
        let harness = Harness::new(None).await;
        let start = harness.clock.now();
        let result = leaf_result(500..510, Observation::NotFound);
        let first = start - TimeDelta::seconds(50);
        harness
            .preload(
                &node,
                (0..3)
                    .map(|i| (result.clone(), first + TimeDelta::seconds(i)))
                    .collect(),
            )
            .await;
        let capture = Capture::with_clock(harness.clock.clone());
        let _guard = capture.install();
        let (_watch, view) = harness.start(node.clone()).await;
        let mut reporter = harness.reporter(&node, &view);

        reporter.tick(0).unwrap();
        for gauge in [
            "follow_lag_blocks",
            "follow_next_height",
            "sweep_running",
            "sweep_next_height",
            "sweep_until_height",
        ] {
            assert!(harness.gauge(gauge, &node, None).is_some(), "{gauge}");
        }
        assert_eq!(harness.gauge("missing", &node, Some("leaf")), Some(10));
        assert_eq!(harness.gauge("sweep_eta_seconds", &node, None), None);
        assert_eq!(harness.total(), Some(10));
        assert!(capture.with_message("summary").is_empty());

        for tick in 1..=8 {
            harness.clock.advance(GAUGE_INTERVAL);
            reporter.tick(tick).unwrap();
            let logged = capture.with_message("summary").len();
            assert_eq!(logged, tick as usize / 4, "after tick {tick}");
        }
        let logged = summaries(&capture);
        assert_eq!(logged.len(), 2);
        assert_eq!(logged[1] - logged[0], TimeDelta::seconds(60));
    }

    #[tokio::test]
    async fn the_total_gauge_sums_every_node() {
        let (node_a, _fake_a) = serve_fake([]).await;
        let (mut node_b, _fake_b) = serve_fake([]).await;
        node_b.label = "other".to_owned();
        let harness = Harness::new(None).await;
        let now = harness.clock.now();
        for (node, range) in [(&node_a, 500..510), (&node_b, 500..515)] {
            harness
                .preload(
                    node,
                    (0..3)
                        .map(|_| (leaf_result(range.clone(), Observation::NotFound), now))
                        .collect(),
                )
                .await;
        }
        let (_watch_a, view_a) = harness.start(node_a.clone()).await;
        let (_watch_b, view_b) = harness.start(node_b.clone()).await;
        let slots = [(node_a, view_a), (node_b, view_b)]
            .into_iter()
            .map(|(node, view)| NodeViewSlot { node, view })
            .collect();
        let mut reporter = harness.watchdog.start_reporter(harness.tips.clone(), slots);
        reporter.tick(0).unwrap();
        assert_eq!(harness.total(), Some(25));
        let families: Vec<_> = harness.registry.gather();
        assert!(
            families
                .iter()
                .all(|family| family.get_name() != "query_watchdog_confirmed_missing")
        );
    }

    #[tokio::test]
    async fn the_report_reads_the_live_tip_and_a_stepped_back_clock() {
        let (node, _fake) = serve_fake([]).await;
        let harness = Harness::new(None).await;
        let now = harness.clock.now();
        harness
            .preload(
                &node,
                (0..3)
                    .map(|_| {
                        (
                            leaf_result(500..510, Observation::NotFound),
                            now + TimeDelta::seconds(100),
                        )
                    })
                    .collect(),
            )
            .await;
        let (_watch, view) = harness.start(node.clone()).await;
        let slot = NodeViewSlot {
            node: node.clone(),
            view: view.clone(),
        };
        let reported = ReportedNode::new(slot);
        let tips = {
            let mut tips = Tips::default();
            tips.observed(&node.label, Height(1_500));
            tips
        };
        let report = reported.report(&tips, now).unwrap();
        assert_eq!(report.summary.follow_lag_blocks, 510);
        let leaf = &report.summary.kinds[0];
        assert_eq!(
            leaf.oldest_age,
            Some(Duration::ZERO),
            "first missing after now"
        );
        assert_eq!(report.summary.not_found_units, 10);
        assert_eq!(leaf.missing_count, 10);

        // The reporter takes the live tip from its channel.
        harness.set_height(&node, 1_500);
        let mut reporter = harness.reporter(&node, &view);
        reporter.tick(0).unwrap();
        assert_eq!(harness.gauge("follow_lag_blocks", &node, None), Some(510));
    }

    #[tokio::test]
    async fn a_node_without_a_view_is_an_error() {
        let (node, _fake) = serve_fake([]).await;
        let (_sender, receiver) = view::channel();
        let reported = ReportedNode::new(NodeViewSlot {
            node,
            view: receiver,
        });
        let now = DateTime::from_timestamp(1_000_000, 0).unwrap();
        assert!(reported.report(&Tips::default(), now).is_err());
    }

    #[tokio::test]
    async fn the_reporter_keeps_ticking_while_the_node_hangs() {
        let (node, fake) = serve_fake([]).await;
        fake.hang.store(true, Ordering::SeqCst);
        let timeouts = ProbeTimeouts {
            range_head: Duration::from_secs(30),
            single_head: Duration::from_secs(30),
            json: Duration::from_secs(30),
            peer_fetch_head: Duration::from_secs(30),
        };
        let harness = Harness::with_timeouts(options(None), timeouts).await;
        let first = harness.clock.now() - TimeDelta::seconds(30);
        harness
            .preload(
                &node,
                (0..3)
                    .map(|i| {
                        (
                            leaf_result(500..510, Observation::NotFound),
                            first + TimeDelta::seconds(i),
                        )
                    })
                    .collect(),
            )
            .await;
        let capture = Capture::with_clock(harness.clock.clone());
        let _guard = capture.install();
        let (watch, view) = harness.start(node.clone()).await;
        let reporter = harness.reporter(&node, &view);
        let watch_task = tokio::spawn(watch.run());
        let reporter_task = tokio::spawn(reporter.run());

        tokio::time::timeout(Duration::from_secs(5), async {
            while capture.with_message("summary").len() < 3 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("three summaries while the node hangs");
        watch_task.abort();
        reporter_task.abort();

        let logged = summaries(&capture);
        assert!(logged.len() >= 3);
        assert_eq!(logged[1] - logged[0], TimeDelta::seconds(60));
        assert_eq!(logged[2] - logged[1], TimeDelta::seconds(60));
        assert_eq!(
            fake.requests.lock().unwrap().len(),
            1,
            "one request, still open"
        );
    }

    /// A report with the given cumulative counters.
    fn report_with(
        node: &WatchedNode,
        errors: &[(NotServed, u64)],
        forgotten_rows: u64,
    ) -> crate::report::NodeReport {
        let mut counters = WatchCounters {
            forgotten_rows,
            ..WatchCounters::default()
        };
        for (not_served, times) in errors {
            for _ in 0..*times {
                counters.errors.count(*not_served);
            }
        }
        crate::report::NodeReport {
            node: node.clone(),
            node_lag_blocks: 0,
            summary: crate::view::NodeSummary {
                tip_height: Height(1),
                follow_lag_blocks: 0,
                merklized_state_lag_blocks: None,
                not_found_units: 0,
                kinds: Vec::new(),
            },
            counters,
            progress: NodeProgress {
                follow_next_height: Height(0),
                sweep: SweepState::NeverSwept,
            },
            sweep_eta: None,
        }
    }

    #[tokio::test]
    async fn the_summary_logs_counter_differences_and_warns_once() {
        let (node, _fake) = serve_fake([]).await;
        let capture = Capture::default();
        let _guard = capture.install();
        let (_sender, receiver) = view::channel();
        let mut reported = ReportedNode::new(NodeViewSlot {
            node: node.clone(),
            view: receiver,
        });
        let transport = NotServed::Failed(crate::outcome::RequestFailure::Transport);
        let server = |code| {
            NotServed::Failed(crate::outcome::RequestFailure::Status(
                crate::outcome::FailedStatus::new(StatusCode::from_u16(code).unwrap()).unwrap(),
            ))
        };
        let errors = [(NotServed::NotFound, 2), (server(500), 1)];
        reported.log(&report_with(&node, &errors, 4));
        let errors = [(NotServed::NotFound, 3), (server(500), 1)];
        reported.log(&report_with(&node, &errors, 4));

        let summaries = capture.with_message("summary");
        assert_eq!(summaries[0].target, "query_watchdog::report");
        assert_eq!(summaries[0].fields["errors"], r#"{"404": 2, "500": 1}"#);
        assert_eq!(summaries[0].fields["forgotten"], "4");
        assert_eq!(summaries[1].fields["errors"], r#"{"404": 1}"#);
        assert_eq!(summaries[1].fields["forgotten"], "0");
        let warnings = capture.with_message("node unhealthy");
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].level, Level::WARN);
        assert_eq!(warnings[0].fields["errors"], r#"{"500": 1}"#);

        let mut all = crate::view::ErrorCounts::default();
        for not_served in [
            NotServed::NotFound,
            server(503),
            server(500),
            server(500),
            transport,
        ] {
            all.count(not_served);
        }
        assert_eq!(
            format!("{all:?}"),
            r#"{"404": 1, "500": 2, "503": 1, "transport": 1}"#
        );
    }

    #[tokio::test]
    async fn the_trim_drops_recovery_keys_below_the_window() {
        let (node, fake) = serve_fake([]).await;
        let harness = Harness::new(Some(200)).await;
        let start = harness.clock.now();
        let points = (0..5).flat_map(|_| {
            [700, 705, 850, 855].map(|height| (point_result(height, Observation::NotFound), start))
        });
        let range = (0..5).map(|_| (leaf_result(790..810, Observation::NotFound), start));
        harness.preload(&node, points.chain(range).collect()).await;
        let (mut watch, _view) = harness.start(node).await;
        watch.recovery = ChunkQueue::confirmed(watch.missing.set());

        // Window start 800: the queued keys below it are dropped, the range is clipped.
        watch.trim_step().await.unwrap();
        fake.requests.lock().unwrap().clear();
        watch.retry_step().await.unwrap();
        let heads = fake.heads();
        assert!(!heads.is_empty());
        for path in heads {
            let height: u64 = path.rsplit('/').next().unwrap().parse().unwrap();
            assert!(height >= 800, "{path}");
        }
    }

    /// Confirmed `lc_leaf_proof` rows at heights 1 to 3 with their recovery queue queued and the
    /// row of height 2 removed, as a sweep chunk would before its turn.
    async fn recovery_with_a_stale_key(
        fake: &FakeNode,
        node: WatchedNode,
        harness: &Harness,
    ) -> NodeWatch<ManualClock> {
        let _ = fake;
        preload_confirmed_points(harness, &node, 3).await;
        let (mut watch, _view) = harness.start(node).await;
        watch.recovery = ChunkQueue::confirmed(watch.missing.set());
        let now = watch.clock().now();
        watch
            .missing
            .apply(
                MissingUpdate::Observed(point_result(2, Observation::Present)),
                now,
            )
            .await
            .unwrap();
        watch
    }

    #[tokio::test]
    async fn a_stale_recovery_key_that_answers_200_changes_nothing() {
        let (node, fake) = serve_fake([]).await;
        let harness = Harness::new(None).await;
        let mut watch = recovery_with_a_stale_key(&fake, node, &harness).await;
        watch.retry_step().await.unwrap();
        assert_eq!(watch.missing.set().rows().count(), 0);
        assert!(watch.recovery.is_empty());
    }

    #[tokio::test]
    async fn a_stale_recovery_key_that_answers_404_starts_a_fresh_row() {
        let (node, fake) = serve_fake([]).await;
        let harness = Harness::new(None).await;
        let mut watch = recovery_with_a_stale_key(&fake, node, &harness).await;
        fake.all_404.store(true, Ordering::SeqCst);
        let now = watch.clock().now();
        watch.retry_step().await.unwrap();
        let rows: Vec<_> = watch.missing.set().rows().collect();
        assert_eq!(rows.len(), 3);
        let fresh = &rows[1];
        assert_eq!(fresh.key.first_unit(), 2);
        assert_eq!(fresh.state.probe_count().get(), 1);
        assert_eq!(fresh.state.first_missing_at(), now);
        assert_eq!(fresh.state.retry().delay, RetryDelay::FIRST);
    }

    #[tokio::test]
    async fn a_failed_refinement_pauses_the_sweep_gate() {
        let (node, fake) = serve_fake([805]).await;
        let harness = Harness::new(Some(200)).await;
        let (mut watch, _view) = harness.start(node).await;

        // The sweep chunk 800..900: the leaf HEAD says 404, the first bisection HEAD fails.
        *fake.leaf_budget.lock().unwrap() = Some(1);
        assert!(watch.sweep_step().await.unwrap() > 0);
        assert!(is_paused(&watch));
        assert_eq!(watch.sweep_step().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn two_gaps_are_summed_in_the_gauge() {
        let (node, _fake) = serve_fake((750..760).chain(770..775)).await;
        let harness = Harness::new(None).await;
        let (mut watch, view) = harness.start(node.clone()).await;
        let mut reporter = harness.reporter(&node, &view);

        watch.check_probe(&leaf(700..800)).await.unwrap();
        for _ in 0..2 {
            harness.clock.advance(Duration::from_secs(10));
            watch.retry_step().await.unwrap();
        }
        reporter.tick(1).unwrap();
        assert_eq!(harness.total(), Some(15));
    }

    fn server_error() -> crate::outcome::RequestFailure {
        crate::outcome::RequestFailure::Status(
            crate::outcome::FailedStatus::new(StatusCode::INTERNAL_SERVER_ERROR).unwrap(),
        )
    }

    /// 2000 failed `lc_leaf_proof` rows at heights 1000 to 2999, due after a minute.
    async fn preload_failed_points(harness: &Harness, node: &WatchedNode) {
        let start = harness.clock.now();
        let results = (1_000..3_000)
            .map(|height| {
                let failed = Observation::Failed(server_error());
                (point_result(height, failed), start)
            })
            .collect();
        harness.preload(node, results).await;
    }

    #[tokio::test]
    async fn failed_rows_do_not_delay_a_new_gap_from_being_confirmed() {
        let (node, fake) = serve_fake([5]).await;
        fake.failing_points.store(true, Ordering::SeqCst);
        let harness = Harness::with_options(WatchOptions {
            request_interval: Duration::from_millis(100),
            ..options(None)
        })
        .await;
        harness.set_height(&node, 5_000);
        preload_failed_points(&harness, &node).await;
        let (mut watch, _view) = harness.start(node).await;
        harness.clock.advance(Duration::from_secs(61));

        let now = watch.clock().now();
        let gap = leaf_result(5..6, Observation::NotFound);
        watch
            .missing
            .apply(MissingUpdate::Observed(gap), now)
            .await
            .unwrap();
        let confirmed_gap = |watch: &NodeWatch<ManualClock>| {
            let state = watch
                .missing
                .set()
                .rows()
                .find(|row| row.key.kind() == DataKind::Leaf)
                .unwrap()
                .state;
            let retry = state.retry();
            let delay = TimeDelta::from_std(retry.delay.duration()).unwrap();
            // The row was written at its retry time minus its delay.
            state.is_confirmed().then(|| retry.next_at - delay)
        };
        let confirmed_at = loop {
            watch.retry_step().await.unwrap();
            if let Some(at) = confirmed_gap(&watch) {
                break at;
            }
            assert!(watch.clock().now() - now < TimeDelta::seconds(60));
        };
        let waited = confirmed_at - now;
        assert!(waited <= TimeDelta::seconds(17), "{waited}");
        assert!(
            watch.missing.set().rows().count() >= 2_000,
            "failed rows stay"
        );
    }

    #[tokio::test]
    async fn failed_rows_do_not_stop_recovery_from_draining() {
        let (node, _fake) = serve_fake([]).await;
        let harness = Harness::with_options(WatchOptions {
            request_interval: Duration::from_secs(1),
            ..options(None)
        })
        .await;
        harness.set_height(&node, 5_000);
        preload_failed_points(&harness, &node).await;
        preload_confirmed_points(&harness, &node, 40).await;
        let (mut watch, _view) = harness.start(node).await;
        harness.clock.advance(Duration::from_secs(61));

        for _ in 0..8 {
            assert_eq!(watch.retry_step().await.unwrap(), 5);
        }
        assert!(watch.recovery.is_empty());
        let rows: Vec<_> = watch.missing.set().rows().collect();
        assert_eq!(rows.len(), 2_000, "only the confirmed rows were probed");
        assert!(rows.iter().all(|row| !row.state.is_confirmed()));
    }

    #[tokio::test]
    async fn an_epoch_failure_does_not_pause_the_sweep() {
        let (node, fake) = serve_fake([]).await;
        *fake.config.lock().unwrap() =
            r#"{"config":{"epoch_height":30,"epoch_start_block":61}}"#.to_owned();
        fake.failing_stake_table.store(true, Ordering::SeqCst);
        let harness = Harness::new(None).await;
        harness.set_height(&node, 300);
        let epochs = harness
            .watchdog
            .fetch_epochs(std::slice::from_ref(&node))
            .await
            .unwrap();
        let (mut watch, _view) = harness.start_with(node, epochs).await;

        assert!(watch.sweep_step().await.unwrap() > 0);
        assert!(fake.requests_to("/v1/node/stake-table/5") > 0);
        assert!(!watch.counters.errors.failures().is_empty());
        assert!(!is_paused(&watch));
    }

    #[tokio::test]
    async fn a_lagging_node_probes_nothing_above_its_own_height_and_never_counts() {
        let (node, fake) = serve_fake(600..1_000).await;
        let harness = Harness::with_options(WatchOptions {
            sweep_once: true,
            ..options(None)
        })
        .await;
        harness.set_height(&node, 500);
        harness.set_height(
            &WatchedNode::new(Url::parse("http://other:1/").unwrap()).unwrap(),
            1_000,
        );
        let (watch, view) = harness.start(node.clone()).await;
        let mut reporter = harness.reporter(&node, &view);
        let task = tokio::spawn(watch.run());
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let done = matches!(
                    view.borrow().as_ref().unwrap().progress.sweep,
                    SweepState::Done { .. }
                );
                if done {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the sweep ends");
        task.abort();

        for path in fake.heads() {
            if let Some(end) = path.strip_prefix("/v1/availability/leaf/") {
                let end: u64 = end.rsplit('/').next().unwrap().parse().unwrap();
                assert!(end <= 490, "{path}");
            }
        }
        reporter.tick(1).unwrap();
        assert_eq!(harness.total(), Some(0));
        assert_eq!(harness.gauge("node_lag_blocks", &node, None), Some(500));
    }

    #[tokio::test]
    async fn a_node_that_answers_late_starts_from_its_own_height_without_skipping() {
        let (node, fake) = serve_fake([]).await;
        let harness = Harness::with_options(WatchOptions {
            sweep_once: true,
            ..options(None)
        })
        .await;
        harness
            .tips_sender
            .send_modify(|tips| tips.observed("other:1", Height(1_000)));
        let (sender, view) = view::channel();
        let watch = harness
            .watchdog
            .start_node(node.clone(), harness.tips.clone(), Epochs::Off, sender)
            .await
            .unwrap();
        let node_store = harness.store.node(&node.label);
        assert!(node_store.load_progress().await.unwrap().is_none());
        let task = tokio::spawn(watch.run());

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(node_store.load_progress().await.unwrap().is_none());
        assert!(matches!(
            view.borrow().as_ref().unwrap().progress.sweep,
            SweepState::NeverSwept
        ));

        harness.set_height(&node, 500);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let done = matches!(
                    view.borrow().as_ref().unwrap().progress.sweep,
                    SweepState::Done { .. }
                );
                if done {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the sweep ends");
        task.abort();

        assert_eq!(
            view.borrow().as_ref().unwrap().progress.follow_next_height,
            Height(490)
        );
        let heads = fake.heads();
        assert!(
            heads.contains(&"/v1/availability/leaf/0/100".to_owned()),
            "{heads:?}"
        );
        assert!(
            heads.contains(&"/v1/availability/leaf/400/490".to_owned()),
            "{heads:?}"
        );
    }

    #[tokio::test]
    async fn persisted_rows_above_the_nodes_height_are_dropped_and_never_count() {
        let (node, _fake) = serve_fake([]).await;
        let harness = Harness::new(None).await;
        let start = harness.clock.now() - TimeDelta::seconds(600);
        let rows = (0..5).flat_map(|_| {
            [
                (point_result(900, Observation::NotFound), start),
                (leaf_result(880..900, Observation::NotFound), start),
                (leaf_result(400..410, Observation::NotFound), start),
            ]
        });
        harness.preload(&node, rows.collect()).await;
        harness.set_height(&node, 500);
        let (watch, _view) = harness.start(node).await;

        let kept: Vec<_> = watch
            .missing
            .set()
            .rows()
            .map(|row| row.key.units())
            .collect();
        assert_eq!(kept, vec![400..410]);
        assert_eq!(
            not_found_units(&watch),
            10,
            "only the row below the node's height counts"
        );
    }

    #[tokio::test]
    async fn a_sweep_chunk_above_the_nodes_height_waits() {
        let (node, fake) = serve_fake([]).await;
        let harness = Harness::new(None).await;
        let started_at = harness.clock.now();
        let sweep = RunningSweep {
            started_at,
            start_height: Height(800),
            next_height: Height(800),
            until_height: Height(990),
        };
        let progress = NodeProgress {
            follow_next_height: Height(490),
            sweep: SweepState::Running {
                sweep,
                last_completed_at: None,
            },
        };
        harness
            .store
            .node(&node.label)
            .save_progress(&progress)
            .await
            .unwrap();
        harness.set_height(&node, 500);
        let (mut watch, _view) = harness.start(node).await;

        assert_eq!(watch.sweep_step().await.unwrap(), 0);
        assert!(fake.heads().is_empty());
        assert_eq!(watch.progress, progress);
    }

    #[tokio::test]
    async fn a_drained_recovery_queue_is_not_followed_by_a_stale_representative() {
        let (node, fake) = serve_fake([]).await;
        let harness = Harness::new(None).await;
        preload_confirmed_points(&harness, &node, 3).await;
        let (mut watch, _view) = harness.start(node).await;
        harness.clock.advance(Duration::from_secs(61));
        watch.recovery = ChunkQueue::confirmed(watch.missing.set());

        assert_eq!(watch.retry_step().await.unwrap(), 3);
        assert_eq!(fake.heads().len(), 3, "no second pass over the first row");
        assert_eq!(watch.missing.set().rows().count(), 0);
    }

    #[tokio::test]
    async fn an_unreachable_node_keeps_its_not_found_units_after_a_restart() {
        let (node, _fake) = serve_fake([]).await;
        let harness = Harness::new(None).await;
        let long_ago = harness.clock.now() - TimeDelta::seconds(600);
        let rows = (0..5).map(|_| (leaf_result(500..510, Observation::NotFound), long_ago));
        harness.preload(&node, rows.collect()).await;
        let stored = NodeProgress {
            follow_next_height: Height(990),
            sweep: SweepState::NeverSwept,
        };
        harness
            .store
            .node(&node.label)
            .save_progress(&stored)
            .await
            .unwrap();
        let (sender, view) = view::channel();
        let watch = harness
            .watchdog
            .start_node(node.clone(), harness.tips.clone(), Epochs::Off, sender)
            .await
            .unwrap();
        assert_eq!(watch.progress, stored);
        let mut reporter = harness.reporter(&node, &view);

        reporter.tick(1).unwrap();
        assert_eq!(harness.total(), Some(10));
    }

    #[tokio::test]
    async fn confirmed_rows_are_probed_in_rotation_so_a_repaired_newer_row_leaves() {
        let (node, _fake) = serve_fake([1]).await;
        let harness = Harness::new(None).await;
        let now = harness.clock.now();
        let old = (0..5).map(|_| {
            (
                leaf_result(1..2, Observation::NotFound),
                now - TimeDelta::seconds(600),
            )
        });
        let newer = (0..5).map(|_| {
            (
                leaf_result(10..11, Observation::NotFound),
                now - TimeDelta::seconds(300),
            )
        });
        harness.preload(&node, old.chain(newer).collect()).await;
        let (mut watch, _view) = harness.start(node).await;

        for _ in 0..3 {
            harness.clock.advance(Duration::from_secs(61));
            watch.retry_step().await.unwrap();
        }
        let rows: Vec<_> = watch.missing.set().rows().collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key.units(), 1..2);
        assert!(rows[0].state.is_confirmed());
    }

    #[tokio::test]
    async fn rows_above_a_lowered_frontier_stop_counting_without_being_dropped() {
        let (node, _fake) = serve_fake([]).await;
        let harness = Harness::new(None).await;
        let long_ago = harness.clock.now() - TimeDelta::seconds(600);
        let rows = (0..5).map(|_| (leaf_result(500..510, Observation::NotFound), long_ago));
        harness.preload(&node, rows.collect()).await;
        let (mut watch, _view) = harness.start(node.clone()).await;
        let window = harness.watchdog.options.sweep_window();
        assert_eq!(not_found_units(&watch), 10);

        harness.set_height(&node, 505);
        watch.frontier = Frontier::new(Height(505), window);
        assert_eq!(not_found_units(&watch), 0);
        assert_eq!(watch.missing.set().rows().count(), 1);

        watch.frontier = Frontier::new(Height(1_000), window);
        assert_eq!(not_found_units(&watch), 10);
    }

    /// A poller over one started node per slot and the receiver of its times.
    fn block_time_poller(
        harness: &Harness,
        slots: Vec<NodeViewSlot>,
    ) -> (BlockTimePoller<ManualClock>, BlockTimesReceiver) {
        let (sender, receiver) = crate::block_time::channel();
        (
            harness.watchdog.start_block_time_poller(slots, sender),
            receiver,
        )
    }

    fn slot(node: &WatchedNode, view: &ViewReceiver) -> NodeViewSlot {
        NodeViewSlot {
            node: node.clone(),
            view: view.clone(),
        }
    }

    fn header_requests(fake: &FakeNode, heights: &BTreeSet<Height>) -> usize {
        heights
            .iter()
            .map(|height| fake.requests_to(&format!("/{}", header_route(*height))))
            .sum()
    }

    #[tokio::test]
    async fn the_block_time_poller_fills_the_missing_row_blocks() {
        let (node, fake) = serve_fake([]).await;
        let harness = Harness::new(None).await;
        preload_confirmed_points(&harness, &node, 3).await;
        let (_watch, view) = harness.start(node.clone()).await;
        let shown = view.borrow().as_ref().unwrap().missing_row_blocks();
        assert!(!shown.is_empty());
        let (mut poller, times) = block_time_poller(&harness, vec![slot(&node, &view)]);

        poller.poll_once().await;

        for height in &shown {
            let expected = DateTime::from_timestamp(1_700_000_000 + height.0 as i64, 0);
            assert_eq!(times.borrow().get(*height), expected, "{height}");
        }
        // Only the listed rows' first blocks: not the newest block (999) or the follow height.
        let header_paths = fake
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, path)| path.starts_with("/v1/availability/header/"))
            .count();
        assert_eq!(header_paths, shown.len());
        assert_eq!(header_requests(&fake, &[Height(999)].into()), 0);
    }

    #[tokio::test]
    async fn a_poll_stops_at_the_header_budget() {
        let (node, fake) = serve_fake([]).await;
        let harness = Harness::with_options(WatchOptions {
            request_interval: HEADER_POLL_BUDGET / 3 + Duration::from_millis(1),
            ..options(None)
        })
        .await;
        preload_confirmed_points(&harness, &node, 10).await;
        let (_watch, view) = harness.start(node.clone()).await;
        let shown = view.borrow().as_ref().unwrap().missing_row_blocks();
        assert!(shown.len() > 4, "{} row blocks", shown.len());
        let (mut poller, _times) = block_time_poller(&harness, vec![slot(&node, &view)]);

        poller.poll_once().await;

        // One request per interval: the fourth starts after the budget.
        assert_eq!(header_requests(&fake, &shown), 3);
    }

    #[tokio::test]
    async fn header_failures_are_not_counted_as_fetch_errors() {
        let (node, fake) = serve_fake([]).await;
        fake.headers_missing.store(true, Ordering::SeqCst);
        let harness = Harness::new(None).await;
        preload_confirmed_points(&harness, &node, 3).await;
        let (_watch, view) = harness.start(node.clone()).await;
        let before = harness.fetch_errors();
        let (mut poller, _times) = block_time_poller(&harness, vec![slot(&node, &view)]);

        poller.poll_once().await;

        let shown = view.borrow().as_ref().unwrap().missing_row_blocks();
        assert_eq!(header_requests(&fake, &shown), shown.len());
        assert_eq!(harness.fetch_errors(), before);
    }

    #[tokio::test]
    async fn a_header_missing_on_the_first_node_is_read_from_the_next() {
        let (first, fake_first) = serve_fake([]).await;
        let (second, fake_second) = serve_fake([]).await;
        fake_first.headers_missing.store(true, Ordering::SeqCst);
        let harness = Harness::new(None).await;
        preload_confirmed_points(&harness, &first, 3).await;
        let (_watch_first, view_first) = harness.start(first.clone()).await;
        let (_watch_second, view_second) = harness.start(second.clone()).await;
        let shown = view_first.borrow().as_ref().unwrap().missing_row_blocks();
        let slots = vec![slot(&first, &view_first), slot(&second, &view_second)];
        let (mut poller, times) = block_time_poller(&harness, slots);

        poller.poll_once().await;

        for height in &shown {
            assert!(times.borrow().get(*height).is_some(), "{height}");
        }
        assert!(header_requests(&fake_first, &shown) > 0);
        assert!(header_requests(&fake_second, &shown) > 0);
    }

    #[tokio::test]
    async fn a_height_no_node_has_reached_is_not_recorded_unserved() {
        let (node, fake) = serve_fake([]).await;
        let harness = Harness::new(None).await;
        preload_confirmed_points(&harness, &node, 3).await;
        let (_watch, started) = harness.start(node.clone()).await;
        let shown = started.borrow().as_ref().unwrap().missing_row_blocks();
        // Newest block 0: no node has reached any of the row blocks 1 to 3.
        let mut low = started.borrow().clone().unwrap();
        low.frontier = Frontier::new(Height(1), harness.watchdog.options.sweep_window());
        let (sender, view) = view::channel();
        sender.send_replace(Some(low));
        let (mut poller, times) = block_time_poller(&harness, vec![slot(&node, &view)]);

        poller.poll_once().await;

        assert_eq!(header_requests(&fake, &shown), 0);
        let now = harness.clock.now();
        let to_fetch = poller.unserved.to_fetch(&shown, &times.borrow(), now);
        assert_eq!(to_fetch, shown.iter().rev().copied().collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn a_height_leaving_every_view_is_dropped_from_the_times() {
        let (node, _fake) = serve_fake([]).await;
        let harness = Harness::new(None).await;
        preload_confirmed_points(&harness, &node, 3).await;
        let (_watch, started) = harness.start(node.clone()).await;
        let (sender, view) = view::channel();
        sender.send_replace(started.borrow().clone());
        let (mut poller, times) = block_time_poller(&harness, vec![slot(&node, &view)]);
        poller.poll_once().await;
        assert_ne!(*times.borrow(), BlockTimes::default());

        sender.send_replace(None);
        poller.poll_once().await;

        assert_eq!(*times.borrow(), BlockTimes::default());
    }

    #[tokio::test]
    async fn one_poll_fetches_at_most_the_header_cap() {
        let (node, fake) = serve_fake([]).await;
        let harness = Harness::new(None).await;
        preload_confirmed_points(&harness, &node, 40).await;
        let (_watch, view) = harness.start(node.clone()).await;
        let shown = view.borrow().as_ref().unwrap().missing_row_blocks();
        assert!(shown.len() > MAX_HEADERS_PER_POLL, "{}", shown.len());
        let (mut poller, times) = block_time_poller(&harness, vec![slot(&node, &view)]);

        poller.poll_once().await;

        assert_eq!(header_requests(&fake, &shown), MAX_HEADERS_PER_POLL);
        let newest: Vec<_> = shown.iter().rev().take(MAX_HEADERS_PER_POLL).collect();
        assert!(newest.iter().all(|h| times.borrow().get(**h).is_some()));
    }

    #[tokio::test]
    async fn a_node_below_the_height_is_not_asked_for_its_header() {
        let (lagging, fake_lagging) = serve_fake([]).await;
        let (ahead, _fake_ahead) = serve_fake([]).await;
        let harness = Harness::new(None).await;
        harness.set_height(&lagging, 10);
        preload_confirmed_points(&harness, &ahead, 20).await;
        let (_watch_lagging, view_lagging) = harness.start(lagging.clone()).await;
        let (_watch_ahead, view_ahead) = harness.start(ahead.clone()).await;
        let shown = view_ahead.borrow().as_ref().unwrap().missing_row_blocks();
        let slots = vec![slot(&lagging, &view_lagging), slot(&ahead, &view_ahead)];
        let (mut poller, times) = block_time_poller(&harness, slots);

        poller.poll_once().await;

        assert!(times.borrow().get(*shown.last().unwrap()).is_some());
        let newest_lagging = view_lagging.borrow().as_ref().unwrap().newest_block();
        let asked = shown
            .iter()
            .filter(|height| Some(**height) > newest_lagging)
            .map(|height| fake_lagging.requests_to(&format!("/{}", header_route(*height))))
            .sum::<usize>();
        assert_eq!(asked, 0);
    }

    #[tokio::test]
    async fn a_header_no_node_serves_is_asked_again_after_five_minutes() {
        let (node, fake) = serve_fake([]).await;
        fake.headers_missing.store(true, Ordering::SeqCst);
        let harness = Harness::new(None).await;
        preload_confirmed_points(&harness, &node, 3).await;
        let (_watch, view) = harness.start(node.clone()).await;
        let shown = view.borrow().as_ref().unwrap().missing_row_blocks();
        let (mut poller, times) = block_time_poller(&harness, vec![slot(&node, &view)]);

        poller.poll_once().await;
        let first_round = header_requests(&fake, &shown);
        assert_eq!(first_round, shown.len());
        assert_eq!(times.borrow().get(*shown.last().unwrap()), None);

        poller.poll_once().await;
        assert_eq!(header_requests(&fake, &shown), first_round);

        harness
            .clock
            .advance(HEADER_RETRY_INTERVAL + Duration::from_secs(1));
        poller.poll_once().await;
        assert_eq!(header_requests(&fake, &shown), 2 * first_round);
    }
}
