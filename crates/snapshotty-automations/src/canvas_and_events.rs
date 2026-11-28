use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use notify::{Config as NotifyConfig, RecommendedWatcher, RecursiveMode, Watcher};
use snapshotty_config::AfterCaptureType;
use snapshotty_core::{Point, Rect, Size};
use uuid::Uuid;

use crate::models::{
    Automation, AutomationCanvasLayout, AutomationCanvasPoint, AutomationCaptureEventKind,
    AutomationConditionOtherwise, AutomationFileKind, AutomationInvocation, AutomationStep,
    AutomationStepAction, AutomationStepContent,
};
use crate::store_and_toml::{AutomationFolderAccessStore, AutomationStore};
use crate::variables_and_runner::{AutomationInput, AutomationLaunchOutcome};

// =============================================================================
// Canvas Node Graph (`Trigger -> Source -> Steps`, Detached Chains, `skip(n)` Sync)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AutomationCanvasNodeId {
    Trigger,
    Source,
    Step(Uuid),
}

impl AutomationCanvasNodeId {
    pub fn layout_key(self) -> String {
        match self {
            Self::Trigger => AutomationCanvasLayout::TRIGGER_KEY.to_string(),
            Self::Source => AutomationCanvasLayout::SOURCE_KEY.to_string(),
            Self::Step(id) => id.hyphenated().to_string(),
        }
    }

    pub fn step_id(self) -> Option<Uuid> {
        match self {
            Self::Step(id) => Some(id),
            Self::Trigger | Self::Source => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AutomationCanvasLink {
    pub from: AutomationCanvasNodeId,
    pub to: AutomationCanvasNodeId,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AutomationCanvasGraph {
    steps: HashMap<Uuid, AutomationStep>,
    step_order: Vec<Uuid>,
    next: HashMap<AutomationCanvasNodeId, Uuid>,
    pub positions: HashMap<AutomationCanvasNodeId, Point>,
}

impl Default for AutomationCanvasGraph {
    fn default() -> Self {
        Self::new()
    }
}

impl AutomationCanvasGraph {
    pub const NODE_SIZE: Size = Size {
        width: 232.0,
        height: 60.0,
    };
    pub const COLUMN_SPACING: f64 = 296.0;
    pub const ROW_SPACING: f64 = 120.0;

    pub fn new() -> Self {
        let mut g = Self {
            steps: HashMap::new(),
            step_order: Vec::new(),
            next: HashMap::new(),
            positions: HashMap::new(),
        };
        g.tidy_up();
        g
    }

    pub fn from_automation(automation: &Automation) -> Self {
        let mut graph = Self {
            steps: HashMap::new(),
            step_order: Vec::new(),
            next: HashMap::new(),
            positions: HashMap::new(),
        };

        let mut previous = AutomationCanvasNodeId::Source;
        for step in &automation.steps {
            graph.add_node(step.clone());
            graph.next.insert(previous, step.id);
            previous = AutomationCanvasNodeId::Step(step.id);
        }

        if let Some(layout) = &automation.canvas {
            for chain in &layout.detached {
                let mut prev_detached: Option<Uuid> = None;
                for step in chain {
                    if graph.steps.contains_key(&step.id) {
                        continue;
                    }
                    graph.add_node(step.clone());
                    if let Some(prev_id) = prev_detached {
                        graph
                            .next
                            .insert(AutomationCanvasNodeId::Step(prev_id), step.id);
                    }
                    prev_detached = Some(step.id);
                }
            }

            for node in graph.all_nodes() {
                let key = node.layout_key();
                if let Some(pt) = layout.positions.get(&key).or_else(|| {
                    layout
                        .positions
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(&key))
                        .map(|(_, v)| v)
                }) {
                    graph.positions.insert(node, pt.to_point());
                }
            }
        }

        if graph.positions.len() < graph.all_nodes().len() {
            graph.place_missing_nodes();
        }
        graph
    }

    pub fn all_nodes(&self) -> Vec<AutomationCanvasNodeId> {
        let mut nodes = vec![
            AutomationCanvasNodeId::Trigger,
            AutomationCanvasNodeId::Source,
        ];
        nodes.extend(
            self.step_order
                .iter()
                .copied()
                .map(AutomationCanvasNodeId::Step),
        );
        nodes
    }

    pub fn step(&self, id: Uuid) -> Option<&AutomationStep> {
        self.steps.get(&id)
    }

    /// Ordered step UUIDs reachable from `Source`.
    pub fn chain(&self) -> Vec<Uuid> {
        let mut result = Vec::new();
        let mut seen = HashSet::new();
        let mut cursor = self.next.get(&AutomationCanvasNodeId::Source).copied();
        while let Some(id) = cursor {
            if !seen.insert(id) {
                break;
            }
            result.push(id);
            cursor = self.next.get(&AutomationCanvasNodeId::Step(id)).copied();
        }
        result
    }

    pub fn chain_steps(&self) -> Vec<AutomationStep> {
        self.chain()
            .into_iter()
            .filter_map(|id| self.steps.get(&id).cloned())
            .collect()
    }

    /// Unconnected step chains on the canvas, each ordered from its head node.
    pub fn detached_chains(&self) -> Vec<Vec<Uuid>> {
        let attached: HashSet<Uuid> = self.chain().into_iter().collect();
        let targets: HashSet<Uuid> = self.next.values().copied().collect();
        let mut visited = attached;
        let mut chains = Vec::new();

        for &id in &self.step_order {
            if visited.contains(&id) || targets.contains(&id) {
                continue;
            }
            let mut ch = Vec::new();
            let mut cursor = Some(id);
            while let Some(curr) = cursor {
                if !visited.insert(curr) {
                    break;
                }
                ch.push(curr);
                cursor = self.next.get(&AutomationCanvasNodeId::Step(curr)).copied();
            }
            chains.push(ch);
        }

        for &id in &self.step_order {
            if visited.contains(&id) {
                continue;
            }
            let mut ch = Vec::new();
            let mut cursor = Some(id);
            while let Some(curr) = cursor {
                if !visited.insert(curr) {
                    break;
                }
                ch.push(curr);
                cursor = self.next.get(&AutomationCanvasNodeId::Step(curr)).copied();
            }
            chains.push(ch);
        }

        chains
    }

    pub fn detached_ids(&self) -> HashSet<Uuid> {
        let attached: HashSet<Uuid> = self.chain().into_iter().collect();
        self.step_order
            .iter()
            .copied()
            .filter(|id| !attached.contains(id))
            .collect()
    }

    pub fn links(&self) -> Vec<AutomationCanvasLink> {
        let mut result = vec![AutomationCanvasLink {
            from: AutomationCanvasNodeId::Trigger,
            to: AutomationCanvasNodeId::Source,
        }];
        for node in self.all_nodes() {
            if let Some(&target) = self.next.get(&node) {
                result.push(AutomationCanvasLink {
                    from: node,
                    to: AutomationCanvasNodeId::Step(target),
                });
            }
        }
        result
    }

    pub fn successor(&self, node: AutomationCanvasNodeId) -> Option<AutomationCanvasNodeId> {
        if node == AutomationCanvasNodeId::Trigger {
            return Some(AutomationCanvasNodeId::Source);
        }
        self.next
            .get(&node)
            .copied()
            .map(AutomationCanvasNodeId::Step)
    }

    pub fn predecessor(&self, node: AutomationCanvasNodeId) -> Option<AutomationCanvasNodeId> {
        match node {
            AutomationCanvasNodeId::Trigger => None,
            AutomationCanvasNodeId::Source => Some(AutomationCanvasNodeId::Trigger),
            AutomationCanvasNodeId::Step(id) => {
                self.next.iter().find(|(_, v)| **v == id).map(|(k, _)| *k)
            }
        }
    }

    pub fn position(&self, node: AutomationCanvasNodeId) -> Point {
        self.positions.get(&node).copied().unwrap_or(Point::ZERO)
    }

    pub fn frame(&self, node: AutomationCanvasNodeId) -> Rect {
        let c = self.position(node);
        Rect::new(
            c.x - Self::NODE_SIZE.width * 0.5,
            c.y - Self::NODE_SIZE.height * 0.5,
            Self::NODE_SIZE.width,
            Self::NODE_SIZE.height,
        )
    }

    pub fn bounds(&self) -> Rect {
        let nodes = self.all_nodes();
        let Some(first) = nodes.first() else {
            return Rect::ZERO;
        };
        let mut acc = self.frame(*first);
        for n in nodes.iter().skip(1) {
            acc = acc.union(self.frame(*n));
        }
        acc
    }

    pub fn can_connect(&self, from: AutomationCanvasNodeId, to: AutomationCanvasNodeId) -> bool {
        if from == AutomationCanvasNodeId::Trigger || from == to {
            return false;
        }
        let Some(target) = to.step_id() else {
            return false;
        };
        if !self.steps.contains_key(&target) {
            return false;
        }
        if self.next.get(&from) == Some(&target) {
            return false;
        }
        let AutomationCanvasNodeId::Step(origin) = from else {
            return true;
        };
        let mut cursor = Some(target);
        let mut seen = HashSet::new();
        while let Some(curr) = cursor {
            if !seen.insert(curr) {
                break;
            }
            if curr == origin {
                return false;
            }
            cursor = self.next.get(&AutomationCanvasNodeId::Step(curr)).copied();
        }
        true
    }

    // --- Structural Mutations (with automatic Condition `skip(n)` recomputation) ---

    pub fn connect(&mut self, from: AutomationCanvasNodeId, to: AutomationCanvasNodeId) -> bool {
        if !self.can_connect(from, to) {
            return false;
        }
        let Some(target) = to.step_id() else {
            return false;
        };
        self.reconciling_skips(|g| {
            if let Some(prev) = g.predecessor(to) {
                g.next.remove(&prev);
            }
            g.next.insert(from, target);
        });
        true
    }

    pub fn disconnect(&mut self, from: AutomationCanvasNodeId) {
        if self.next.contains_key(&from) {
            self.reconciling_skips(|g| {
                g.next.remove(&from);
            });
        }
    }

    pub fn cut_link(&mut self, from: AutomationCanvasNodeId, to: AutomationCanvasNodeId) -> bool {
        let Some(target) = to.step_id() else {
            return false;
        };
        if self.next.get(&from) != Some(&target) {
            return false;
        }
        self.disconnect(from);
        true
    }

    pub fn insert(
        &mut self,
        step: AutomationStep,
        after: Option<AutomationCanvasNodeId>,
        at: Option<Point>,
    ) {
        let prev_bounds = self.bounds();
        let anchor = if after == Some(AutomationCanvasNodeId::Trigger) {
            Some(AutomationCanvasNodeId::Source)
        } else {
            after
        };
        let following = anchor.and_then(|a| self.next.get(&a).copied());
        let step_id = step.id;

        self.reconciling_skips(|g| {
            g.add_node(step);
            if let Some(a) = anchor {
                g.next.insert(a, step_id);
                if let Some(f) = following {
                    g.next.insert(AutomationCanvasNodeId::Step(step_id), f);
                }
            }
        });

        let placed = if let Some(pt) = at {
            pt
        } else if let Some(f) = following {
            let spot = self.position(AutomationCanvasNodeId::Step(f));
            self.shift_chain(AutomationCanvasNodeId::Step(f), Self::COLUMN_SPACING);
            spot
        } else if let Some(a) = anchor {
            self.free_spot_right_of(a)
        } else {
            self.free_spot_near(Point::new(
                prev_bounds.center().x,
                prev_bounds.max_y() + Self::ROW_SPACING,
            ))
        };
        self.positions
            .insert(AutomationCanvasNodeId::Step(step_id), placed);
    }

    pub fn remove(&mut self, id: Uuid) {
        if !self.steps.contains_key(&id) {
            return;
        }
        self.reconciling_skips(|g| {
            let prev = g.predecessor(AutomationCanvasNodeId::Step(id));
            let following = g.next.remove(&AutomationCanvasNodeId::Step(id));
            if let Some(p) = prev {
                if let Some(f) = following {
                    g.next.insert(p, f);
                } else {
                    g.next.remove(&p);
                }
            }
            g.steps.remove(&id);
            g.step_order.retain(|&x| x != id);
        });
        self.positions.remove(&AutomationCanvasNodeId::Step(id));
    }

    pub fn delete(&mut self, id: Uuid) {
        self.remove(id);
    }

    pub fn update(&mut self, step: AutomationStep) {
        if self.steps.contains_key(&step.id) {
            self.steps.insert(step.id, step);
        }
    }

    /// Auto-layouts all nodes on a tidy grid: run chain on row 0, detached chains below.
    pub fn tidy_up(&mut self) {
        let origin = Point::ZERO;
        self.positions
            .insert(AutomationCanvasNodeId::Trigger, origin);
        self.positions.insert(
            AutomationCanvasNodeId::Source,
            Point::new(origin.x + Self::COLUMN_SPACING, origin.y),
        );
        for (idx, id) in self.chain().into_iter().enumerate() {
            self.positions.insert(
                AutomationCanvasNodeId::Step(id),
                Point::new(
                    origin.x + Self::COLUMN_SPACING * ((idx + 2) as f64),
                    origin.y,
                ),
            );
        }
        for (row, detached) in self.detached_chains().into_iter().enumerate() {
            for (idx, id) in detached.into_iter().enumerate() {
                self.positions.insert(
                    AutomationCanvasNodeId::Step(id),
                    Point::new(
                        origin.x + Self::COLUMN_SPACING * ((idx + 2) as f64),
                        origin.y + Self::ROW_SPACING * ((row + 1) as f64),
                    ),
                );
            }
        }
    }

    pub fn auto_layout(&mut self) {
        self.tidy_up();
    }

    pub fn applied_to(&self, automation: &Automation) -> Automation {
        let mut copy = automation.clone();
        copy.steps = self.chain_steps();

        let mut points = BTreeMap::new();
        for (&node, &pt) in &self.positions {
            points.insert(node.layout_key(), AutomationCanvasPoint::from(pt));
        }
        let detached: Vec<Vec<AutomationStep>> = self
            .detached_chains()
            .into_iter()
            .map(|ch| {
                ch.into_iter()
                    .filter_map(|id| self.steps.get(&id).cloned())
                    .collect()
            })
            .collect();

        copy.canvas = Some(AutomationCanvasLayout::new(points, detached));
        copy
    }

    // --- Private Helpers ---

    fn add_node(&mut self, step: AutomationStep) {
        let id = step.id;
        self.steps.insert(id, step);
        if !self.step_order.contains(&id) {
            self.step_order.push(id);
        }
    }

    fn reconciling_skips<F>(&mut self, mutate: F)
    where
        F: FnOnce(&mut Self),
    {
        let before = self.chain();
        let mut ranges: HashMap<Uuid, (Vec<Uuid>, usize)> = HashMap::new();

        for (index, &id) in before.iter().enumerate() {
            if let Some(step) = self.steps.get(&id)
                && let Some(AutomationStepAction::Condition(cfg)) = step.action()
                && let AutomationConditionOtherwise::Skip(count) = cfg.otherwise
                && count > 0
            {
                let end = (index + 1 + count).min(before.len());
                let slice = before[index + 1..end].to_vec();
                let steps_after = before.len().saturating_sub(1 + index);
                ranges.insert(id, (slice, steps_after));
            }
        }

        mutate(self);

        if ranges.is_empty() {
            return;
        }

        let after = self.chain();
        for (index, &id) in after.iter().enumerate() {
            let Some((old_range, steps_after_before)) = ranges.get(&id) else {
                continue;
            };
            let Some(mut step) = self.steps.get(&id).cloned() else {
                continue;
            };
            let Some(AutomationStepAction::Condition(mut cfg)) = step.action().cloned() else {
                continue;
            };
            let AutomationConditionOtherwise::Skip(count) = cfg.otherwise else {
                continue;
            };

            let members: HashSet<Uuid> = old_range.iter().copied().collect();
            let following = &after[index + 1..];
            let mut last_offset = 0usize;
            for (offset, candidate) in following.iter().enumerate() {
                if members.contains(candidate) {
                    last_offset = offset + 1;
                }
            }
            let remaining = following.len();
            let updated = if count > *steps_after_before {
                count.max(remaining)
            } else if last_offset > 0 {
                last_offset
            } else {
                1.max(count.min(remaining))
            };

            if updated != count {
                cfg.otherwise = AutomationConditionOtherwise::Skip(
                    updated.min(AutomationConditionOtherwise::MAX_SKIP),
                );
                step.content = AutomationStepContent::Action(AutomationStepAction::Condition(cfg));
                self.steps.insert(id, step);
            }
        }
    }

    fn place_missing_nodes(&mut self) {
        if !self
            .positions
            .contains_key(&AutomationCanvasNodeId::Trigger)
            || !self.positions.contains_key(&AutomationCanvasNodeId::Source)
        {
            self.tidy_up();
            return;
        }
        let all_step_ids: Vec<Uuid> = self
            .chain()
            .into_iter()
            .chain(self.detached_chains().into_iter().flatten())
            .collect();
        for id in all_step_ids {
            let node = AutomationCanvasNodeId::Step(id);
            if !self.positions.contains_key(&node) {
                let anchor = self
                    .predecessor(node)
                    .unwrap_or(AutomationCanvasNodeId::Source);
                let spot = self.free_spot_right_of(anchor);
                self.positions.insert(node, spot);
            }
        }
    }

    fn free_spot_right_of(&self, node: AutomationCanvasNodeId) -> Point {
        let anchor = self.position(node);
        self.free_spot_near(Point::new(anchor.x + Self::COLUMN_SPACING, anchor.y))
    }

    fn free_spot_near(&self, point: Point) -> Point {
        let mut candidate = point;
        for _ in 0..20 {
            let candidate_rect = Rect::new(
                candidate.x - Self::NODE_SIZE.width * 0.5,
                candidate.y - Self::NODE_SIZE.height * 0.5,
                Self::NODE_SIZE.width,
                Self::NODE_SIZE.height,
            )
            .inset(-12.0, -12.0);
            let taken = self.positions.values().any(|other| {
                let other_rect = Rect::new(
                    other.x - Self::NODE_SIZE.width * 0.5,
                    other.y - Self::NODE_SIZE.height * 0.5,
                    Self::NODE_SIZE.width,
                    Self::NODE_SIZE.height,
                );
                candidate_rect.intersection(other_rect).is_some()
            });
            if !taken {
                return candidate;
            }
            candidate.y += Self::ROW_SPACING;
        }
        candidate
    }

    fn shift_chain(&mut self, start: AutomationCanvasNodeId, dx: f64) {
        let mut cursor = Some(start);
        let mut seen = HashSet::new();
        while let Some(curr) = cursor {
            if !seen.insert(curr) {
                break;
            }
            if let Some(pos) = self.positions.get_mut(&curr) {
                pos.x += dx;
            }
            cursor = self.successor(curr);
        }
    }
}

// =============================================================================
// M7 Event Trigger Limits & Origin Tracker (10-Minute Loop Guard)
// =============================================================================

pub struct AutomationEventLimits;

impl AutomationEventLimits {
    pub const MAX_PENDING_PER_AUTOMATION: usize = 20;
    pub const MAX_CONCURRENT_RUNS: usize = 2;
    pub const BURST_LIMIT: usize = 30;
    pub const BURST_WINDOW: Duration = Duration::from_secs(60);
    pub const OWN_FILE_MEMORY: Duration = Duration::from_secs(600);
    pub const CLIPBOARD_POLL_INTERVAL: Duration = Duration::from_secs(1);
    pub const FOLDER_COALESCE_DELAY: Duration = Duration::from_millis(400);
    pub const FOLDER_STABILITY_DELAY: Duration = Duration::from_millis(600);
    pub const FOLDER_MAX_SETTLE_TIME: Duration = Duration::from_secs(600);
    pub const FOLDER_MAX_EMPTY_TIME: Duration = Duration::from_secs(30);
    pub const FOLDER_MAX_RESCAN_INTERVAL: Duration = Duration::from_secs(5);
}

pub struct AutomationFileOriginTracker {
    written: Mutex<HashMap<PathBuf, Instant>>,
    memory: Duration,
    now_fn: Arc<dyn Fn() -> Instant + Send + Sync>,
}

impl Default for AutomationFileOriginTracker {
    fn default() -> Self {
        Self::new(
            AutomationEventLimits::OWN_FILE_MEMORY,
            Arc::new(Instant::now),
        )
    }
}

impl AutomationFileOriginTracker {
    pub const MAX_ENTRIES: usize = 512;

    pub fn new(memory: Duration, now_fn: Arc<dyn Fn() -> Instant + Send + Sync>) -> Self {
        Self {
            written: Mutex::new(HashMap::new()),
            memory,
            now_fn,
        }
    }

    pub fn mark_written(&self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        let now = (self.now_fn)();
        let mut guard = self.written.lock().unwrap();
        for path in paths {
            guard.insert(Self::canonical_key(path), now);
        }
        if guard.len() > Self::MAX_ENTRIES {
            let mem = self.memory;
            guard.retain(|_, &mut stamp| now.saturating_duration_since(stamp) <= mem);
            if guard.len() > Self::MAX_ENTRIES {
                let mut entries: Vec<(PathBuf, Instant)> =
                    guard.iter().map(|(k, v)| (k.clone(), *v)).collect();
                entries.sort_by_key(|(_, t)| *t);
                let drop_count = entries.len() / 2;
                for (k, _) in entries.into_iter().take(drop_count) {
                    guard.remove(&k);
                }
            }
        }
    }

    pub fn was_written_by_snapshotty(&self, path: &Path) -> bool {
        let key = Self::canonical_key(path);
        let now = (self.now_fn)();
        let mut guard = self.written.lock().unwrap();
        let Some(&stamp) = guard.get(&key) else {
            return false;
        };
        if now.saturating_duration_since(stamp) > self.memory {
            guard.remove(&key);
            return false;
        }
        true
    }

    pub fn is_own_file(&self, path: &Path) -> bool {
        self.was_written_by_snapshotty(path)
    }

    pub fn reset(&self) {
        self.written.lock().unwrap().clear();
    }

    /// Resolves parent directory symlinks even when the target file does not yet exist!
    fn canonical_key(path: &Path) -> PathBuf {
        let norm = normalize_path_lexical(path);
        let Some(fname) = norm.file_name() else {
            return norm;
        };
        let parent = norm.parent().unwrap_or_else(|| Path::new("."));
        let resolved_parent = parent
            .canonicalize()
            .unwrap_or_else(|_| parent.to_path_buf());
        resolved_parent.join(fname)
    }
}

fn normalize_path_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

// =============================================================================
// M7 Folder Watcher (`notify` + Baseline + 0.6s File-Size Stability Settle)
// =============================================================================

#[derive(Debug, Clone, Copy)]
pub struct AutomationFolderWatcherTiming {
    pub coalesce: Duration,
    pub stability: Duration,
    pub max_settle: Duration,
    pub max_empty: Duration,
    pub max_rescan_interval: Duration,
}

impl Default for AutomationFolderWatcherTiming {
    fn default() -> Self {
        Self {
            coalesce: AutomationEventLimits::FOLDER_COALESCE_DELAY,
            stability: AutomationEventLimits::FOLDER_STABILITY_DELAY,
            max_settle: AutomationEventLimits::FOLDER_MAX_SETTLE_TIME,
            max_empty: AutomationEventLimits::FOLDER_MAX_EMPTY_TIME,
            max_rescan_interval: AutomationEventLimits::FOLDER_MAX_RESCAN_INTERVAL,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PendingFolderFile {
    size: u64,
    size_since: Instant,
    first_seen: Instant,
}

#[derive(Debug, Clone)]
struct ListedFile {
    name: String,
    path: PathBuf,
    size: u64,
}

struct WatcherScannerState {
    known: HashSet<String>,
    pending: HashMap<String, PendingFolderFile>,
}

pub struct AutomationFolderWatcher {
    folder: PathBuf,
    timing: AutomationFolderWatcherTiming,
    now_fn: Arc<dyn Fn() -> Instant + Send + Sync>,
    is_own_file: Arc<dyn Fn(&Path) -> bool + Send + Sync>,
    on_new_files: Arc<dyn Fn(Vec<PathBuf>) + Send + Sync>,
    on_folder_gone: Arc<dyn Fn() + Send + Sync>,
    state: Arc<Mutex<WatcherScannerState>>,
    stop_flag: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl AutomationFolderWatcher {
    pub fn new<FNew>(
        folder: PathBuf,
        timing: AutomationFolderWatcherTiming,
        now_fn: Arc<dyn Fn() -> Instant + Send + Sync>,
        is_own_file: Arc<dyn Fn(&Path) -> bool + Send + Sync>,
        on_new_files: FNew,
    ) -> Self
    where
        FNew: Fn(Vec<PathBuf>) + Send + Sync + 'static,
    {
        let resolved = folder.canonicalize().unwrap_or(folder);
        let initial_known = Self::list_supported_files(&resolved)
            .into_iter()
            .map(|f| f.name)
            .collect();
        Self {
            folder: resolved,
            timing,
            now_fn,
            is_own_file,
            on_new_files: Arc::new(on_new_files),
            on_folder_gone: Arc::new(|| {}),
            state: Arc::new(Mutex::new(WatcherScannerState {
                known: initial_known,
                pending: HashMap::new(),
            })),
            stop_flag: Arc::new(AtomicBool::new(false)),
            worker: Mutex::new(None),
        }
    }

    pub fn with_on_folder_gone<FGone>(mut self, f: FGone) -> Self
    where
        FGone: Fn() + Send + Sync + 'static,
    {
        self.on_folder_gone = Arc::new(f);
        self
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// Starts watching the top-level directory via `notify` on a background thread.
    pub fn start(&self) -> bool {
        if !self.folder.is_dir() {
            return false;
        }
        let mut worker_guard = self.worker.lock().unwrap();
        if worker_guard.is_some() {
            return true;
        }
        self.stop_flag.store(false, Ordering::Relaxed);

        // Refresh baseline right on start so existing files never trigger.
        {
            let mut st = self.state.lock().unwrap();
            st.known = Self::list_supported_files(&self.folder)
                .into_iter()
                .map(|f| f.name)
                .collect();
            st.pending.clear();
        }

        let (tx, rx) = mpsc::channel();
        let Ok(mut watcher) = RecommendedWatcher::new(
            move |res| {
                let _ = tx.send(res);
            },
            NotifyConfig::default(),
        ) else {
            return false;
        };

        if watcher
            .watch(&self.folder, RecursiveMode::NonRecursive)
            .is_err()
        {
            return false;
        }

        let folder = self.folder.clone();
        let timing = self.timing;
        let now_fn = Arc::clone(&self.now_fn);
        let is_own = Arc::clone(&self.is_own_file);
        let on_new = Arc::clone(&self.on_new_files);
        let on_gone = Arc::clone(&self.on_folder_gone);
        let state = Arc::clone(&self.state);
        let stop_flag = Arc::clone(&self.stop_flag);

        let handle = thread::spawn(move || {
            let _keep_watcher_alive = watcher;
            let mut next_timeout = Duration::from_millis(250);
            while !stop_flag.load(Ordering::Relaxed) {
                match rx.recv_timeout(next_timeout) {
                    Ok(Ok(_event)) => {
                        if !folder.is_dir() {
                            on_gone();
                            break;
                        }
                        thread::sleep(timing.coalesce.min(Duration::from_millis(100)));
                        while rx.try_recv().is_ok() {}
                    }
                    Ok(Err(_)) | Err(RecvTimeoutError::Timeout) => {
                        if !folder.is_dir() {
                            on_gone();
                            break;
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }

                let has_pending =
                    Self::run_scan(&folder, &timing, &*now_fn, &*is_own, &*on_new, &state);
                next_timeout = if has_pending {
                    timing.stability.min(timing.max_rescan_interval)
                } else {
                    Duration::from_millis(250)
                };
            }
        });

        *worker_guard = Some(handle);
        true
    }

    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(handle) = self.worker.lock().unwrap().take() {
            let _ = handle.join();
        }
    }

    /// Runs an immediate directory scan and settle check (used in tests and manual nudges).
    pub fn scan_now(&self) {
        Self::run_scan(
            &self.folder,
            &self.timing,
            &*self.now_fn,
            &*self.is_own_file,
            &*self.on_new_files,
            &self.state,
        );
    }

    fn run_scan(
        folder: &Path,
        timing: &AutomationFolderWatcherTiming,
        now_fn: &dyn Fn() -> Instant,
        is_own_file: &dyn Fn(&Path) -> bool,
        on_new_files: &dyn Fn(Vec<PathBuf>),
        state: &Mutex<WatcherScannerState>,
    ) -> bool {
        let files = Self::list_supported_files(folder);
        let now = now_fn();
        let present: HashSet<String> = files.iter().map(|f| f.name.clone()).collect();

        let (mut ready, has_pending) = {
            let mut st = state.lock().unwrap();
            // Forget deleted files so a re-added file with the same name fires again!
            st.known.retain(|name| present.contains(name));
            st.pending.retain(|name, _| present.contains(name));

            let mut ready = Vec::new();
            for file in files {
                if st.known.contains(&file.name) {
                    continue;
                }
                let Some(mut entry) = st.pending.get(&file.name).copied() else {
                    st.pending.insert(
                        file.name,
                        PendingFolderFile {
                            size: file.size,
                            size_since: now,
                            first_seen: now,
                        },
                    );
                    continue;
                };

                if entry.size != file.size {
                    entry.size = file.size;
                    entry.size_since = now;
                    st.pending.insert(file.name, entry);
                    continue;
                }

                if file.size > 0
                    && now.saturating_duration_since(entry.size_since) >= timing.stability
                {
                    st.pending.remove(&file.name);
                    st.known.insert(file.name);
                    if !is_own_file(&file.path) {
                        ready.push(file.path);
                    }
                    continue;
                }

                let age = now.saturating_duration_since(entry.first_seen);
                if age > timing.max_settle || (file.size == 0 && age > timing.max_empty) {
                    st.pending.remove(&file.name);
                    st.known.insert(file.name);
                }
            }
            (ready, !st.pending.is_empty())
        };

        if !ready.is_empty() {
            ready.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
            on_new_files(ready);
        }
        has_pending
    }

    fn list_supported_files(folder: &Path) -> Vec<ListedFile> {
        let Ok(entries) = fs::read_dir(folder) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            if AutomationFileKind::of(&path).is_none() {
                continue;
            }
            // Top-level regular files only (use symlink_metadata or metadata; regular files only).
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            out.push(ListedFile {
                name,
                path,
                size: meta.len(),
            });
        }
        out
    }
}

impl Drop for AutomationFolderWatcher {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(handle) = self.worker.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

// =============================================================================
// M7 Clipboard Watcher (Own-Write & Concealed/Transient Data Filtering)
// =============================================================================

pub trait AutomationClipboardReading: Send + Sync {
    fn change_count(&self) -> u64;
    fn mime_types(&self) -> Vec<String>;
    fn file_paths(&self) -> Vec<PathBuf>;
}

pub struct AutomationClipboardWatcher {
    clipboard: Arc<dyn AutomationClipboardReading>,
    is_own_write: Arc<dyn Fn(u64) -> bool + Send + Sync>,
    is_snapshotty_frontmost: Arc<dyn Fn() -> bool + Send + Sync>,
    is_snapshotty_file: Arc<dyn Fn(&Path) -> bool + Send + Sync>,
    on_image_copied: Arc<dyn Fn(u64) + Send + Sync>,
    last_change_count: Mutex<u64>,
    stop_flag: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl AutomationClipboardWatcher {
    pub const PRIVATE_TYPES: [&'static str; 5] = [
        "x-kde-passwordManagerHint",
        "application/x-nspasteboard-concealed-type",
        "org.nspasteboard.ConcealedType",
        "org.nspasteboard.TransientType",
        "org.nspasteboard.AutoGeneratedType",
    ];

    pub const IMAGE_TYPES: [&'static str; 15] = [
        "image/png",
        "image/jpeg",
        "image/webp",
        "image/gif",
        "image/tiff",
        "image/bmp",
        "image/heic",
        "image/avif",
        "public.png",
        "public.tiff",
        "public.jpeg",
        "public.heic",
        "org.webmproject.webp",
        "com.compuserve.gif",
        "PNG",
    ];

    pub const FILE_URI_TYPES: [&'static str; 3] = [
        "text/uri-list",
        "x-special/gnome-copied-files",
        "public.file-url",
    ];

    pub fn new<FCopied>(
        clipboard: Arc<dyn AutomationClipboardReading>,
        is_own_write: Arc<dyn Fn(u64) -> bool + Send + Sync>,
        is_snapshotty_frontmost: Arc<dyn Fn() -> bool + Send + Sync>,
        is_snapshotty_file: Arc<dyn Fn(&Path) -> bool + Send + Sync>,
        on_image_copied: FCopied,
    ) -> Self
    where
        FCopied: Fn(u64) + Send + Sync + 'static,
    {
        let initial = clipboard.change_count();
        Self {
            clipboard,
            is_own_write,
            is_snapshotty_frontmost,
            is_snapshotty_file,
            on_image_copied: Arc::new(on_image_copied),
            last_change_count: Mutex::new(initial),
            stop_flag: Arc::new(AtomicBool::new(false)),
            worker: Mutex::new(None),
        }
    }

    pub fn start(&self, interval: Duration) {
        let mut guard = self.worker.lock().unwrap();
        if guard.is_some() {
            return;
        }
        *self.last_change_count.lock().unwrap() = self.clipboard.change_count();
        self.stop_flag.store(false, Ordering::Relaxed);

        let stop = Arc::clone(&self.stop_flag);
        let clip = Arc::clone(&self.clipboard);
        let own = Arc::clone(&self.is_own_write);
        let front = Arc::clone(&self.is_snapshotty_frontmost);
        let snap_file = Arc::clone(&self.is_snapshotty_file);
        let cb = Arc::clone(&self.on_image_copied);
        let mut last = clip.change_count();

        let handle = thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                thread::sleep(interval);
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let count = clip.change_count();
                if count != last {
                    last = count;
                    if Self::evaluate_clipboard(count, &*clip, &*own, &*front, &*snap_file) {
                        cb(count);
                    }
                }
            }
        });
        *guard = Some(handle);
    }

    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.worker.lock().unwrap().take() {
            let _ = h.join();
        }
    }

    pub fn is_running(&self) -> bool {
        self.worker.lock().unwrap().is_some()
    }

    /// Runs a single poll tick synchronously (deterministic for tests).
    pub fn poll(&self) -> bool {
        let count = self.clipboard.change_count();
        {
            let mut last = self.last_change_count.lock().unwrap();
            if count == *last {
                return false;
            }
            *last = count;
        }
        if self.should_fire(count) {
            (self.on_image_copied)(count);
            true
        } else {
            false
        }
    }

    pub fn should_fire(&self, change_count: u64) -> bool {
        Self::evaluate_clipboard(
            change_count,
            &*self.clipboard,
            &*self.is_own_write,
            &*self.is_snapshotty_frontmost,
            &*self.is_snapshotty_file,
        )
    }

    fn evaluate_clipboard(
        change_count: u64,
        clipboard: &dyn AutomationClipboardReading,
        is_own_write: &dyn Fn(u64) -> bool,
        is_snapshotty_frontmost: &dyn Fn() -> bool,
        is_snapshotty_file: &dyn Fn(&Path) -> bool,
    ) -> bool {
        if is_own_write(change_count) || is_snapshotty_frontmost() {
            return false;
        }
        let types = clipboard.mime_types();
        if types.is_empty() {
            return false;
        }
        if types.iter().any(|t| {
            Self::PRIVATE_TYPES
                .iter()
                .any(|p| t.eq_ignore_ascii_case(p))
        }) {
            return false;
        }
        if types.iter().any(|t| {
            Self::FILE_URI_TYPES
                .iter()
                .any(|f| t.eq_ignore_ascii_case(f))
        }) {
            let files = clipboard.file_paths();
            let image_files: Vec<&PathBuf> = files
                .iter()
                .filter(|p| {
                    matches!(
                        AutomationFileKind::of(p),
                        Some(AutomationFileKind::Image | AutomationFileKind::Gif)
                    )
                })
                .collect();
            return !image_files.is_empty() && !image_files.iter().any(|p| is_snapshotty_file(p));
        }

        types.iter().any(|t| {
            Self::IMAGE_TYPES
                .iter()
                .any(|img| t.eq_ignore_ascii_case(img))
        })
    }
}

impl Drop for AutomationClipboardWatcher {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.worker.lock().unwrap().take() {
            let _ = h.join();
        }
    }
}

// =============================================================================
// M7 Event Dispatcher (Queue Cap 20, Concurrency Cap 2, >30/60s Circuit Breaker)
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationEventJob {
    pub automation_id: Uuid,
    pub invocation: AutomationInvocation,
    pub file: PathBuf,
    pub is_already_in_history: bool,
}

type EventLaunchFn = Arc<
    dyn Fn(Uuid, AutomationInvocation, AutomationInput) -> AutomationLaunchOutcome + Send + Sync,
>;

struct DispatcherState {
    queues: HashMap<Uuid, VecDeque<AutomationEventJob>>,
    order: VecDeque<Uuid>,
    running: HashMap<Uuid, AutomationEventJob>,
    recent_starts: HashMap<Uuid, Vec<Instant>>,
    paused_automation_ids: BTreeSet<Uuid>,
    dropped_logged: HashSet<Uuid>,
}

pub struct AutomationEventDispatcher {
    launch_fn: Option<EventLaunchFn>,
    now_fn: Arc<dyn Fn() -> Instant + Send + Sync>,
    max_concurrent: usize,
    max_pending: usize,
    burst_limit: usize,
    burst_window: Duration,
    on_burst_paused: Option<Arc<dyn Fn(Uuid) + Send + Sync>>,
    state: Arc<Mutex<DispatcherState>>,
}

impl AutomationEventDispatcher {
    /// Creates an event dispatcher that executes admitted jobs immediately via `launch_fn`.
    pub fn new<F>(launch_fn: F) -> Self
    where
        F: Fn(Uuid, AutomationInvocation, AutomationInput) -> AutomationLaunchOutcome
            + Send
            + Sync
            + 'static,
    {
        Self {
            launch_fn: Some(Arc::new(launch_fn)),
            now_fn: Arc::new(Instant::now),
            max_concurrent: AutomationEventLimits::MAX_CONCURRENT_RUNS,
            max_pending: AutomationEventLimits::MAX_PENDING_PER_AUTOMATION,
            burst_limit: AutomationEventLimits::BURST_LIMIT,
            burst_window: AutomationEventLimits::BURST_WINDOW,
            on_burst_paused: None,
            state: Arc::new(Mutex::new(DispatcherState {
                queues: HashMap::new(),
                order: VecDeque::new(),
                running: HashMap::new(),
                recent_starts: HashMap::new(),
                paused_automation_ids: BTreeSet::new(),
                dropped_logged: HashSet::new(),
            })),
        }
    }

    /// Creates a manual/stepped dispatcher where admitted jobs stay in-flight (`running`)
    /// until `complete_job` is called — allowing deterministic verification of concurrency caps
    /// and per-automation serialization without thread-sleep races.
    pub fn new_manual() -> Self {
        Self {
            launch_fn: None,
            now_fn: Arc::new(Instant::now),
            max_concurrent: AutomationEventLimits::MAX_CONCURRENT_RUNS,
            max_pending: AutomationEventLimits::MAX_PENDING_PER_AUTOMATION,
            burst_limit: AutomationEventLimits::BURST_LIMIT,
            burst_window: AutomationEventLimits::BURST_WINDOW,
            on_burst_paused: None,
            state: Arc::new(Mutex::new(DispatcherState {
                queues: HashMap::new(),
                order: VecDeque::new(),
                running: HashMap::new(),
                recent_starts: HashMap::new(),
                paused_automation_ids: BTreeSet::new(),
                dropped_logged: HashSet::new(),
            })),
        }
    }

    pub fn with_clock<F>(mut self, now_fn: F) -> Self
    where
        F: Fn() -> Instant + Send + Sync + 'static,
    {
        self.now_fn = Arc::new(now_fn);
        self
    }

    pub fn with_limits(
        mut self,
        max_concurrent: usize,
        max_pending: usize,
        burst_limit: usize,
        burst_window: Duration,
    ) -> Self {
        self.max_concurrent = max_concurrent;
        self.max_pending = max_pending;
        self.burst_limit = burst_limit;
        self.burst_window = burst_window;
        self
    }

    pub fn with_on_burst_paused<F>(mut self, callback: F) -> Self
    where
        F: Fn(Uuid) + Send + Sync + 'static,
    {
        self.on_burst_paused = Some(Arc::new(callback));
        self
    }

    pub fn running_count(&self) -> usize {
        self.state.lock().unwrap().running.len()
    }

    pub fn active_jobs(&self) -> Vec<AutomationEventJob> {
        self.state
            .lock()
            .unwrap()
            .running
            .values()
            .cloned()
            .collect()
    }

    pub fn pending_count(&self, automation_id: Uuid) -> usize {
        self.state
            .lock()
            .unwrap()
            .queues
            .get(&automation_id)
            .map_or(0, VecDeque::len)
    }

    pub fn is_idle(&self) -> bool {
        let st = self.state.lock().unwrap();
        st.running.is_empty() && st.queues.is_empty()
    }

    pub fn paused_automation_ids(&self) -> BTreeSet<Uuid> {
        self.state.lock().unwrap().paused_automation_ids.clone()
    }

    pub fn is_paused(&self, automation_id: Uuid) -> bool {
        self.state
            .lock()
            .unwrap()
            .paused_automation_ids
            .contains(&automation_id)
    }

    /// Enqueues files for `automation_id` (capped at `max_pending = 20`, deduplicating identical jobs)
    /// and pumps available concurrency slots.
    pub fn enqueue(
        &self,
        automation_id: Uuid,
        invocation: AutomationInvocation,
        files: &[PathBuf],
        is_already_in_history: bool,
    ) {
        if files.is_empty() {
            return;
        }
        {
            let mut st = self.state.lock().unwrap();
            if st.paused_automation_ids.contains(&automation_id) {
                return;
            }
            let max_pending = self.max_pending;
            let mut dropped = 0usize;
            {
                let queue = st.queues.entry(automation_id).or_default();
                for file in files {
                    if queue.len() >= max_pending {
                        dropped += 1;
                        continue;
                    }
                    let job = AutomationEventJob {
                        automation_id,
                        invocation,
                        file: file.clone(),
                        is_already_in_history,
                    };
                    if !queue.contains(&job) {
                        queue.push_back(job);
                    }
                }
            }
            if dropped > 0 {
                st.dropped_logged.insert(automation_id);
            }
            let non_empty = st.queues.get(&automation_id).is_some_and(|q| !q.is_empty());
            if non_empty && !st.order.contains(&automation_id) {
                st.order.push_back(automation_id);
            }
        }
        self.pump();
    }

    pub fn resume(&self, automation_id: Uuid) {
        let mut st = self.state.lock().unwrap();
        st.paused_automation_ids.remove(&automation_id);
        st.recent_starts.remove(&automation_id);
        st.dropped_logged.remove(&automation_id);
    }

    pub fn cancel_pending(&self, automation_id: Option<Uuid>) {
        let mut st = self.state.lock().unwrap();
        Self::cancel_pending_locked(&mut st, automation_id);
    }

    /// Finishes an in-flight manual job and pumps the next waiting job(s).
    pub fn complete_job(&self, automation_id: Uuid, outcome: AutomationLaunchOutcome) {
        {
            let mut st = self.state.lock().unwrap();
            if let AutomationLaunchOutcome::Rejected(rej) = &outcome
                && rej.stops_further_event_runs()
            {
                Self::cancel_pending_locked(&mut st, Some(automation_id));
            }
            st.running.remove(&automation_id);
        }
        self.pump();
    }

    fn cancel_pending_locked(st: &mut DispatcherState, automation_id: Option<Uuid>) {
        if let Some(id) = automation_id {
            st.queues.remove(&id);
            st.order.retain(|&x| x != id);
        } else {
            st.queues.clear();
            st.order.clear();
        }
    }

    fn pump(&self) {
        loop {
            let mut burst_tripped: Option<Uuid> = None;
            let admitted_job: Option<AutomationEventJob> = {
                let mut st = self.state.lock().unwrap();
                if st.running.len() >= self.max_concurrent {
                    None
                } else if let Some(pos) =
                    st.order.iter().position(|id| !st.running.contains_key(id))
                {
                    let auto_id = st.order.remove(pos).unwrap();
                    let next_job = st.queues.get_mut(&auto_id).and_then(VecDeque::pop_front);
                    let remaining = st.queues.get(&auto_id).map_or(0, VecDeque::len);
                    if remaining == 0 {
                        st.queues.remove(&auto_id);
                    } else {
                        st.order.push_back(auto_id);
                    }

                    if let Some(job) = next_job {
                        let now = (self.now_fn)();
                        let window = self.burst_window;
                        let starts = st.recent_starts.entry(auto_id).or_default();
                        starts.retain(|&t| now.saturating_duration_since(t) < window);
                        if starts.len() >= self.burst_limit {
                            st.paused_automation_ids.insert(auto_id);
                            Self::cancel_pending_locked(&mut st, Some(auto_id));
                            st.recent_starts.remove(&auto_id);
                            burst_tripped = Some(auto_id);
                            None
                        } else {
                            starts.push(now);
                            st.running.insert(auto_id, job.clone());
                            Some(job)
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            };

            if let Some(tripped_id) = burst_tripped {
                if let Some(cb) = &self.on_burst_paused {
                    cb(tripped_id);
                }
                continue;
            }

            let Some(job) = admitted_job else {
                break;
            };

            if let Some(launch_fn) = &self.launch_fn {
                let input = AutomationInput::new(vec![job.file.clone()], job.is_already_in_history);
                let outcome = launch_fn(job.automation_id, job.invocation, input);
                let mut st = self.state.lock().unwrap();
                if let AutomationLaunchOutcome::Rejected(rej) = &outcome
                    && rej.stops_further_event_runs()
                {
                    Self::cancel_pending_locked(&mut st, Some(job.automation_id));
                }
                st.running.remove(&job.automation_id);
            }
        }
    }
}

// =============================================================================
// M7 Event Monitor (Coordinates Store Reconcile, Origin Guard & Dispatcher)
// =============================================================================

pub struct AutomationEventMonitor {
    dispatcher: Arc<AutomationEventDispatcher>,
    origin_tracker: Arc<AutomationFileOriginTracker>,
    paused: AtomicBool,
    paused_snapshots: Mutex<HashMap<Uuid, Automation>>,
}

impl AutomationEventMonitor {
    pub fn new(
        dispatcher: Arc<AutomationEventDispatcher>,
        origin_tracker: Arc<AutomationFileOriginTracker>,
    ) -> Self {
        Self {
            dispatcher,
            origin_tracker,
            paused: AtomicBool::new(false),
            paused_snapshots: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
        if paused {
            self.dispatcher.cancel_pending(None);
        }
    }

    pub fn record_burst_pause(&self, store: &AutomationStore, id: Uuid) {
        if let Some(auto) = store.automation(id) {
            self.paused_snapshots
                .lock()
                .unwrap()
                .insert(id, auto.clone());
        }
    }

    /// Reconciles active event automations against `store`, lifting breaker pauses
    /// when a paused automation has been edited or deleted.
    pub fn reconcile(&self, store: &AutomationStore) -> Vec<Automation> {
        if self.is_paused() {
            self.dispatcher.cancel_pending(None);
            return Vec::new();
        }

        let paused_ids = self.dispatcher.paused_automation_ids();
        {
            let mut snaps = self.paused_snapshots.lock().unwrap();
            for id in paused_ids {
                let current = store.automation(id);
                if current.is_none() || snaps.get(&id) != current {
                    self.dispatcher.resume(id);
                    snaps.remove(&id);
                }
            }
        }

        let active: Vec<Automation> = Self::eligible_event_automations(store)
            .into_iter()
            .filter(|a| !self.dispatcher.is_paused(a.id))
            .collect();

        let active_ids: HashSet<Uuid> = active.iter().map(|a| a.id).collect();
        for a in store.automations() {
            if !active_ids.contains(&a.id) {
                self.dispatcher.cancel_pending(Some(a.id));
            }
        }
        active
    }

    pub fn capture_saved(
        &self,
        store: &AutomationStore,
        capture_type: AfterCaptureType,
        paths: &[PathBuf],
    ) {
        if self.is_paused() {
            return;
        }
        let kind = AutomationCaptureEventKind::from(capture_type);
        let existing: Vec<PathBuf> = paths.iter().filter(|p| p.exists()).cloned().collect();
        if existing.is_empty() {
            return;
        }
        for auto in Self::eligible_event_automations(store) {
            if auto
                .capture_event()
                .is_some_and(|kinds| kinds.contains(&kind))
            {
                self.dispatch_accepted(&auto, AutomationInvocation::CaptureSaved, &existing, true);
            }
        }
    }

    pub fn handle_folder_files(
        &self,
        store: &AutomationStore,
        folder_store: &AutomationFolderAccessStore,
        watched_folder: &Path,
        files: &[PathBuf],
    ) {
        if self.is_paused() {
            return;
        }
        let foreign: Vec<PathBuf> = files
            .iter()
            .filter(|p| !self.origin_tracker.was_written_by_snapshotty(p))
            .cloned()
            .collect();
        if foreign.is_empty() {
            return;
        }
        let canon_target = watched_folder
            .canonicalize()
            .unwrap_or_else(|_| watched_folder.to_path_buf());

        for auto in Self::eligible_event_automations(store) {
            if Self::reaches_code_steps(store, &auto) {
                continue;
            }
            let Some((Some(f_ref), _)) = auto.folder_watch() else {
                continue;
            };
            let Some(resolved) = folder_store.resolve(f_ref) else {
                continue;
            };
            let canon_res = resolved.canonicalize().unwrap_or(resolved);
            if canon_res == canon_target {
                self.dispatch_accepted(&auto, AutomationInvocation::FolderWatch, &foreign, true);
            }
        }
    }

    pub fn handle_clipboard_image(
        &self,
        store: &AutomationStore,
        image_path: &Path,
        is_new_file: bool,
    ) {
        if self.is_paused() {
            return;
        }
        if is_new_file {
            self.origin_tracker
                .mark_written(std::slice::from_ref(&image_path.to_path_buf()));
        }
        let files = vec![image_path.to_path_buf()];
        for auto in Self::eligible_event_automations(store) {
            if !auto.runs_on_clipboard_change() || Self::reaches_code_steps(store, &auto) {
                continue;
            }
            self.dispatch_accepted(&auto, AutomationInvocation::ClipboardChange, &files, true);
        }
    }

    fn eligible_event_automations(store: &AutomationStore) -> Vec<Automation> {
        store
            .automations()
            .iter()
            .filter(|a| {
                a.enabled
                    && !a.has_unsupported_source()
                    && !a.needs_review
                    && a.has_event_triggers()
            })
            .cloned()
            .collect()
    }

    fn reaches_code_steps(store: &AutomationStore, automation: &Automation) -> bool {
        automation
            .reachable_automations(|id| store.automation(id))
            .iter()
            .any(Automation::contains_code_steps)
    }

    fn dispatch_accepted(
        &self,
        automation: &Automation,
        invocation: AutomationInvocation,
        files: &[PathBuf],
        is_already_in_history: bool,
    ) {
        let accepted: Vec<PathBuf> = files
            .iter()
            .filter(|p| AutomationFileKind::of(p).is_some_and(|k| automation.accepts_file(k)))
            .cloned()
            .collect();
        if !accepted.is_empty() {
            self.dispatcher
                .enqueue(automation.id, invocation, &accepted, is_already_in_history);
        }
    }
}
